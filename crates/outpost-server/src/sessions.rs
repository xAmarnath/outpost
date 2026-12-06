//! Workspace-owned terminals. Unix shells live in tmux; Windows uses ConPTY.
use crate::{AppState, Result, conflict, invalid};
use axum::{
    Json, Router,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
    routing::{get, post},
};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use outpost_core::{
    error::Error,
    fs::{atomic_write, random_id},
    models::Request,
    validation,
};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as sync_channel,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;

const MAX_SESSIONS: usize = 32;
const REPLAY_BYTES: usize = 1 << 20;
const LISTENER_CHUNKS: usize = 128;

#[derive(Clone, Serialize, Deserialize)]
struct Metadata {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    project: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    created: u64,
}

#[derive(Default)]
pub struct SessionState {
    registry: AsyncMutex<BTreeMap<String, Arc<Terminal>>>,
    closed: AtomicBool,
}
impl SessionState {
    pub fn new() -> Self {
        Self::default()
    }
    /// Kill native consoles and tmux *clients*, leaving detached Unix jobs alive.
    pub async fn drain(&self) {
        self.closed.store(true, Ordering::Release);
        let sessions = std::mem::take(&mut *self.registry.lock().await);
        let waits: Vec<_> = sessions.values().map(|s| s.finished.clone()).collect();
        for session in sessions.into_values() {
            std::thread::spawn(move || session.stop());
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            for done in waits {
                done.cancelled().await;
            }
        })
        .await;
    }
}

struct Listener {
    sender: mpsc::Sender<Vec<u8>>,
    cancelled: CancellationToken,
}
#[derive(Default)]
struct Output {
    history: VecDeque<u8>,
    listeners: BTreeMap<u64, Listener>,
    next_id: u64,
}
impl Output {
    fn publish(&mut self, bytes: &[u8]) {
        let bytes = &bytes[bytes.len().saturating_sub(REPLAY_BYTES)..];
        let excess = (self.history.len() + bytes.len()).saturating_sub(REPLAY_BYTES);
        self.history.drain(..excess);
        self.history.extend(bytes);
        self.listeners.retain(|_, listener| {
            if listener.sender.try_send(bytes.to_vec()).is_err() {
                listener.cancelled.cancel();
                false
            } else {
                true
            }
        });
    }
}
enum Input {
    Bytes(Vec<u8>),
    Resize(PtySize),
}
struct Terminal {
    metadata: Metadata,
    output: Mutex<Output>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    input: sync_channel::SyncSender<Input>,
    running: AtomicBool,
    stopping: AtomicBool,
    cleanup: Option<cap_std::fs::Dir>,
    #[cfg(windows)]
    process_tree: Mutex<Option<crate::process::ProcessTree>>,
    finished: CancellationToken,
}
impl Terminal {
    fn stop(&self) {
        if self.stopping.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(dir) = &self.cleanup {
            let _ = dir.remove_file(script_name(&self.metadata.id));
            let _ = dir.remove_file(metadata_name(&self.metadata.id));
        }
        self.running.store(false, Ordering::Release);
        #[cfg(windows)]
        self.process_tree
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let _ = self.killer.lock().unwrap_or_else(|e| e.into_inner()).kill();
        // The reader keeps draining while ClosePseudoConsole runs on Windows.
        self.master.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.close_listeners();
    }
    fn close_listeners(&self) {
        let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        for listener in output.listeners.values() {
            listener.cancelled.cancel();
        }
        output.listeners.clear();
    }
    fn subscribe(&self) -> (u64, Vec<u8>, mpsc::Receiver<Vec<u8>>, CancellationToken) {
        let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        let (sender, receiver) = mpsc::channel(LISTENER_CHUNKS);
        let cancelled = CancellationToken::new();
        let id = output.next_id;
        output.next_id += 1;
        let history = output.history.iter().copied().collect();
        if self.running.load(Ordering::Acquire) {
            output.listeners.insert(
                id,
                Listener {
                    sender,
                    cancelled: cancelled.clone(),
                },
            );
        } else {
            cancelled.cancel();
        }
        (id, history, receiver, cancelled)
    }
}

fn pty_error(error: impl std::fmt::Display) -> crate::ApiError {
    Error::Internal(format!("terminal: {error}")).into()
}

fn spawn_terminal(
    metadata: Metadata,
    command: CommandBuilder,
    cleanup: Option<cap_std::fs::Dir>,
) -> Result<Arc<Terminal>> {
    // API verified against portable-pty 0.9 src/lib.rs and its shell.rs example.
    let pair = portable_pty::native_pty_system()
        .openpty(size(100, 30))
        .map_err(pty_error)?;
    let mut reader = pair.master.try_clone_reader().map_err(pty_error)?;
    let mut writer = pair.master.take_writer().map_err(pty_error)?;
    let mut child = pair.slave.spawn_command(command).map_err(pty_error)?;
    #[cfg(windows)]
    let process_tree = match child
        .as_raw_handle()
        .ok_or_else(|| std::io::Error::other("terminal child has no process handle"))
        .and_then(|handle| {
            // SAFETY: the PTY child owns this live process handle.
            unsafe { crate::process::ProcessTree::attach(handle) }
        }) {
        Ok(tree) => tree,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
    };
    drop(pair.slave);
    let (input, inputs) = sync_channel::sync_channel(16);
    let terminal = Arc::new(Terminal {
        metadata,
        output: Mutex::new(Output::default()),
        master: Mutex::new(Some(pair.master)),
        killer: Mutex::new(child.clone_killer()),
        input,
        running: AtomicBool::new(true),
        stopping: AtomicBool::new(false),
        cleanup,
        #[cfg(windows)]
        process_tree: Mutex::new(Some(process_tree)),
        finished: CancellationToken::new(),
    });
    let output = terminal.clone();
    std::thread::spawn(move || {
        let mut bytes = [0; 8192];
        loop {
            match reader.read(&mut bytes) {
                Ok(0) | Err(_) => break,
                Ok(n) => output
                    .output
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .publish(&bytes[..n]),
            }
        }
        output.close_listeners();
    });
    let input = terminal.clone();
    std::thread::spawn(move || {
        while input.running.load(Ordering::Acquire) {
            let result = match inputs.recv_timeout(Duration::from_secs(1)) {
                Ok(Input::Bytes(bytes)) => writer.write_all(&bytes),
                Ok(Input::Resize(size)) => {
                    let master = input.master.lock().unwrap_or_else(|e| e.into_inner());
                    master
                        .as_ref()
                        .map(|m| m.resize(size).map_err(std::io::Error::other))
                        .unwrap_or(Ok(()))
                }
                Err(sync_channel::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            };
            if result.is_err() {
                break;
            }
        }
    });
    let waiter = terminal.clone();
    std::thread::spawn(move || {
        let _ = child.wait();
        waiter.stop();
        waiter.finished.cancel();
    });
    Ok(terminal)
}

fn size(cols: i64, rows: i64) -> PtySize {
    PtySize {
        cols: cols.clamp(10, 500) as u16,
        rows: rows.clamp(2, 300) as u16,
        pixel_width: 0,
        pixel_height: 0,
    }
}
fn script_name(id: &str) -> String {
    format!("session-{id}.{}", if cfg!(windows) { "ps1" } else { "sh" })
}
fn metadata_name(id: &str) -> String {
    format!("session-{id}.json")
}
fn checked_id(id: &str) -> Result<()> {
    if validation::session_id(id) {
        Ok(())
    } else {
        Err(invalid("invalid session ID"))
    }
}
fn read_metadata(s: &AppState, id: &str) -> Result<Option<Metadata>> {
    checked_id(id)?;
    let dir = s.workspace.root().open_dir(".wfy")?;
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No).nonblock(true);
    let file = match dir.open_with(metadata_name(id), &options) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid("invalid session metadata"));
    }
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err(invalid("session metadata is too large"));
    }
    let metadata: Metadata = serde_json::from_slice(&bytes)?;
    if metadata.id != id {
        return Err(conflict("session metadata identity mismatch"));
    }
    Ok(Some(metadata))
}
fn remove_metadata(s: &AppState, id: &str) {
    if let Ok(dir) = s.workspace.root().open_dir(".wfy") {
        let _ = dir.remove_file(metadata_name(id));
        let _ = dir.remove_file(script_name(id));
    }
}

#[cfg(not(windows))]
async fn tmux(s: &AppState, args: &[&str]) -> Result<crate::process::CommandOutput> {
    s.run(
        "",
        "tmux",
        &args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        Duration::from_secs(10),
    )
    .await
}
#[cfg(not(windows))]
async fn owned_sessions(s: &AppState) -> Result<BTreeMap<String, Metadata>> {
    let output = tmux(
        s,
        &["list-sessions", "-F", "#{session_name}\t#{session_created}"],
    )
    .await?;
    let mut sessions = BTreeMap::new();
    if output.code != 0 {
        return Ok(sessions);
    }
    if output.truncated {
        return Err(conflict("tmux session list is too large"));
    }
    for line in output.text().lines() {
        let Some((id, created)) = line.split_once('\t') else {
            continue;
        };
        if !validation::session_id(id) {
            continue;
        }
        if let Some(mut meta) = read_metadata(s, id)? {
            if meta.created == 0 {
                meta.created = created.parse().unwrap_or(0);
            }
            sessions.insert(id.into(), meta);
        }
    }
    Ok(sessions)
}

fn shell_command(q: &Request) -> Result<String> {
    let windows = cfg!(windows);
    let command = match q.kind.as_str() {
        "" | "shell" => "".into(),
        "codex" => "codex".into(),
        "claude" => "claude".into(),
        "codex-login" => "codex login --device-auth".into(),
        "claude-login" => "claude auth login".into(),
        "github-login" if windows => "gh auth login --hostname github.com --git-protocol https --web; if ($LASTEXITCODE -eq 0) { gh auth setup-git }".into(),
        "github-login" => "gh auth login --hostname github.com --git-protocol https --web && gh auth setup-git".into(),
        "task" => {
            if q.command.trim().is_empty() || q.command.len() > 128 << 10 || q.command.contains('\0') {
                return Err(invalid("enter a command up to 128 KiB"));
            }
            if windows { format!("$global:LASTEXITCODE = 0\r\n{}\r\nWrite-Host ('[Task exited: {{0}}]' -f $LASTEXITCODE)", q.command) }
            else { format!("{}\nprintf '\\n[Task exited: %s]\\n' \"$?\"", q.command) }
        }
        _ => return Err(invalid("unknown session kind")),
    };
    Ok(command)
}
#[cfg(not(windows))]
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}
#[cfg(windows)]
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn terminal_environment(s: &AppState) -> BTreeMap<String, String> {
    let mut env = crate::assistants::tool_environment(&s.config());
    for key in [
        "NO_COLOR",
        "GIT_TERMINAL_PROMPT",
        "GH_PROMPT_DISABLED",
        "GH_PAGER",
        "TMUX",
        "TMUX_PANE",
    ] {
        env.remove(key);
    }
    env
}
fn pty_command(s: &AppState, meta: &Metadata) -> Result<CommandBuilder> {
    #[cfg(windows)]
    let mut command = {
        let env = terminal_environment(s);
        let path = env.get("PATH").cloned().unwrap_or_default();
        let shell = ["pwsh.exe", "powershell.exe"]
            .iter()
            .find_map(|name| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join(name))
                    .find(|path| path.is_file())
            })
            .ok_or_else(|| invalid("PowerShell is not installed"))?;
        let mut cmd = CommandBuilder::new(shell);
        cmd.args(["-NoLogo", "-NoExit", "-ExecutionPolicy", "Bypass", "-File"]);
        cmd.arg(
            s.workspace
                .root_path()
                .join(".wfy")
                .join(script_name(&meta.id)),
        );
        cmd
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut cmd = CommandBuilder::new("tmux");
        cmd.args(["-u", "attach-session", "-t", &format!("={}", meta.id)]);
        cmd
    };
    command.cwd(if meta.project.is_empty() {
        s.workspace.root_path().to_owned()
    } else {
        s.project_path(&meta.project)?
    });
    command.env_clear();
    for (key, value) in terminal_environment(s) {
        command.env(key, value);
    }
    Ok(command)
}

fn terminal_cleanup(s: &AppState) -> Result<Option<cap_std::fs::Dir>> {
    if cfg!(windows) {
        Ok(Some(s.workspace.root().open_dir(".wfy")?))
    } else {
        Ok(None)
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/sessions", get(list_sessions))
        .route("/api/session", post(start_session))
        .route("/api/session/end", post(end_session))
        .route("/api/terminal/{id}", get(terminal))
}

async fn start_session(
    State(s): State<Arc<AppState>>,
    Json(mut q): Json<Request>,
) -> Result<Json<Value>> {
    if q.id.is_empty() {
        q.id = format!("wfy-{}", random_id());
    }
    checked_id(&q.id)?;
    if q.title.len() > 1024 {
        return Err(invalid("terminal title is too long"));
    }
    let command = shell_command(&q)?;
    let dir = if q.project.is_empty() {
        s.workspace.root_path().to_owned()
    } else {
        s.project_path(&q.project)?
    };
    let mut registry = s.sessions.registry.lock().await;
    if s.shutdown.is_cancelled() || s.sessions.closed.load(Ordering::Acquire) {
        return Err(conflict("host is stopping"));
    }
    registry.retain(|_, terminal| terminal.running.load(Ordering::Acquire));
    if let Some(existing) = registry.get(&q.id) {
        if existing.metadata.project != q.project {
            return Err(conflict("session belongs to another workspace"));
        }
        return Ok(Json(json!({"id":q.id})));
    }
    #[cfg(not(windows))]
    {
        let owned = owned_sessions(&s).await?;
        if let Some(existing) = owned.get(&q.id) {
            if existing.project != q.project {
                return Err(conflict("session belongs to another workspace"));
            }
            return Ok(Json(json!({"id":q.id})));
        }
        if owned.len() >= MAX_SESSIONS {
            return Err(conflict(
                "close an existing terminal before opening more (32 session limit)",
            ));
        }
        if tmux(&s, &["has-session", "-t", &format!("={}", q.id)])
            .await?
            .code
            == 0
        {
            return Err(conflict("session belongs to another workspace"));
        }
    }
    if registry.len() >= MAX_SESSIONS {
        return Err(conflict(
            "close an existing terminal before opening more (32 session limit)",
        ));
    }
    let meta = Metadata {
        id: q.id.clone(),
        title: if q.title.is_empty() {
            if cfg!(windows) {
                "PowerShell"
            } else {
                "Terminal"
            }
            .into()
        } else {
            q.title
        },
        project: q.project,
        kind: q.kind,
        created: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    };
    #[cfg(windows)]
    let script = format!(
        "\u{feff}[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)\r\nSet-Location -LiteralPath {}\r\n{}\r\n",
        quote(&dir.to_string_lossy()),
        command
    );
    #[cfg(not(windows))]
    let script = {
        let settings = s.config();
        let env = terminal_environment(&s);
        let mut script = "#!/bin/bash\nunset CLAUDECODE CLAUDE_CODE_ENTRYPOINT CODEX_THREAD_ID NO_COLOR GH_PROMPT_DISABLED GIT_TERMINAL_PROMPT;\n".to_owned();
        // Persist only explicit settings and CLI lookup paths, never host tokens.
        for (key, value) in &env {
            if settings.env.contains_key(key)
                || key == "PATH"
                || key.starts_with("GIT_AUTHOR_")
                || key.starts_with("GIT_COMMITTER_")
            {
                script.push_str(&format!("export {key}={};\n", quote(value)));
            }
        }
        script.push_str(&format!("{command}\nexec bash -i\n"));
        script
    };
    let builder = pty_command(&s, &meta)?;
    let cleanup = terminal_cleanup(&s)?;
    let metadata_dir = s.workspace.root().open_dir(".wfy")?;
    atomic_write(
        &metadata_dir,
        &script_name(&meta.id),
        script.as_bytes(),
        true,
    )?;
    atomic_write(
        &metadata_dir,
        &metadata_name(&meta.id),
        &serde_json::to_vec(&meta)?,
        true,
    )?;
    #[cfg(not(windows))]
    {
        let script_path = s
            .workspace
            .root_path()
            .join(".wfy")
            .join(script_name(&meta.id));
        let result = tmux(
            &s,
            &[
                "new-session",
                "-d",
                "-s",
                &meta.id,
                "-c",
                &dir.to_string_lossy(),
                "-x",
                "100",
                "-y",
                "30",
                &format!("bash {}", quote(&script_path.to_string_lossy())),
            ],
        )
        .await;
        match result {
            Ok(output) if output.code == 0 => {}
            Ok(output) => {
                remove_metadata(&s, &meta.id);
                return Err(invalid(format!(
                    "start terminal: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
            Err(error) => {
                remove_metadata(&s, &meta.id);
                return Err(error);
            }
        }
    }
    let result = tokio::task::spawn_blocking(move || spawn_terminal(meta, builder, cleanup))
        .await
        .map_err(pty_error)?;
    match result {
        Ok(terminal) => {
            registry.insert(q.id.clone(), terminal);
        }
        Err(error) => {
            #[cfg(windows)]
            remove_metadata(&s, &q.id);
            return Err(error);
        }
    }
    Ok(Json(json!({"id":q.id})))
}

async fn list_sessions(State(s): State<Arc<AppState>>) -> Result<Json<Value>> {
    let mut registry = s.sessions.registry.lock().await;
    registry.retain(|_, terminal| terminal.running.load(Ordering::Acquire));
    #[cfg(windows)]
    let mut items: Vec<_> = registry
        .values()
        .map(|terminal| terminal.metadata.clone())
        .collect();
    #[cfg(not(windows))]
    let mut items: Vec<_> = owned_sessions(&s).await?.into_values().collect();
    items.sort_by_key(|m| (m.created, m.id.clone()));
    Ok(Json(json!(items)))
}
async fn end_session(
    State(s): State<Arc<AppState>>,
    Json(q): Json<Request>,
) -> Result<Json<Value>> {
    checked_id(&q.id)?;
    let mut registry = s.sessions.registry.lock().await;
    let meta = read_metadata(&s, &q.id)?;
    if let Some(meta) = &meta
        && !q.project.is_empty()
        && meta.project != q.project
    {
        return Err(conflict("session belongs to another workspace"));
    }
    #[cfg(not(windows))]
    if meta.is_some()
        && tmux(&s, &["has-session", "-t", &format!("={}", q.id)])
            .await?
            .code
            == 0
    {
        tmux(&s, &["kill-session", "-t", &format!("={}", q.id)])
            .await?
            .success_text()?;
    }
    if let Some(terminal) = registry.remove(&q.id) {
        tokio::task::spawn_blocking(move || terminal.stop())
            .await
            .map_err(pty_error)?;
    }
    remove_metadata(&s, &q.id);
    Ok(Json(json!({"ok":true})))
}
async fn terminal(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response> {
    checked_id(&id)?;
    let mut registry = s.sessions.registry.lock().await;
    if s.shutdown.is_cancelled() || s.sessions.closed.load(Ordering::Acquire) {
        return Err(conflict("host is stopping"));
    }
    registry.retain(|_, terminal| terminal.running.load(Ordering::Acquire));
    #[cfg(not(windows))]
    if !registry.contains_key(&id) {
        let meta = owned_sessions(&s)
            .await?
            .remove(&id)
            .ok_or_else(|| Error::NotFound("session ended; start a new terminal".into()))?;
        if registry.len() >= MAX_SESSIONS {
            return Err(conflict("32 terminal limit"));
        }
        let builder = pty_command(&s, &meta)?;
        let terminal = tokio::task::spawn_blocking(move || spawn_terminal(meta, builder, None))
            .await
            .map_err(pty_error)??;
        registry.insert(id.clone(), terminal);
    }
    let terminal = registry
        .get(&id)
        .cloned()
        .ok_or_else(|| Error::NotFound("session ended; start a new terminal".into()))?;
    let shutdown = s.shutdown.clone();
    Ok(upgrade
        .max_message_size(64 << 10)
        .max_frame_size(64 << 10)
        .on_upgrade(move |socket| bridge(socket, terminal, shutdown)))
}
async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(15), socket.send(message)).await,
        Ok(Ok(()))
    )
}
async fn bridge(mut socket: WebSocket, terminal: Arc<Terminal>, shutdown: CancellationToken) {
    let (id, history, mut receiver, cancelled) = terminal.subscribe();
    if !history.is_empty() && !send(&mut socket, Message::Binary(history.into())).await {
        terminal
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .listeners
            .remove(&id);
        return;
    }
    let mut ticker = tokio::time::interval(Duration::from_secs(25));
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = cancelled.cancelled() => break,
            _ = ticker.tick() => { if !send(&mut socket, Message::Ping(Vec::new().into())).await { break; } },
            chunk = receiver.recv() => match chunk {
                Some(bytes) => if !send(&mut socket, Message::Binary(bytes.into())).await { break; },
                None => break,
            },
            message = socket.recv() => match message {
                Some(Ok(Message::Binary(bytes))) => if terminal.input.try_send(Input::Bytes(bytes.to_vec())).is_err() { break; },
                Some(Ok(Message::Text(text))) => {
                    #[derive(Deserialize)] struct Resize { cols: i64, rows: i64 }
                    if let Ok(resize) = serde_json::from_str::<Resize>(&text)
                        && terminal.input.try_send(Input::Resize(size(resize.cols, resize.rows))).is_err() { break; }
                },
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {},
            }
        }
    }
    terminal
        .output
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .listeners
        .remove(&id);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn real_pty_resize_and_session_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let state =
            AppState::new(tmp.path(), "terminal-unit-tests-with-long-token".into()).unwrap();
        let id = format!("wfy-{}", random_id());
        let _ = start_session(
            State(state.clone()),
            Json(Request {
                id: id.clone(),
                ..Request::default()
            }),
        )
        .await
        .unwrap();
        let terminal = state
            .sessions
            .registry
            .lock()
            .await
            .get(&id)
            .unwrap()
            .clone();
        terminal.input.send(Input::Resize(size(123, 45))).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let current = terminal
                    .master
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .get_size()
                    .unwrap();
                if current.cols == 123 && current.rows == 45 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        {
            let mut registry = state.sessions.registry.lock().await;
            for i in 1..MAX_SESSIONS {
                registry.insert(format!("wfy-cap-{i}"), terminal.clone());
            }
        }
        assert!(matches!(
            start_session(State(state.clone()), Json(Request::default())).await,
            Err(crate::ApiError(Error::Conflict(_)))
        ));
        let _ = end_session(
            State(state.clone()),
            Json(Request {
                id,
                ..Request::default()
            }),
        )
        .await
        .unwrap();
        state.sessions.drain().await;
        assert!(terminal.finished.is_cancelled());
    }
    #[test]
    fn replay_is_bounded_and_slow_listeners_are_disconnected() {
        let mut output = Output::default();
        let (sender, _receiver) = mpsc::channel(1);
        let cancelled = CancellationToken::new();
        output.listeners.insert(
            1,
            Listener {
                sender,
                cancelled: cancelled.clone(),
            },
        );
        output.publish(&[1; 8192]);
        output.publish(&[2; 8192]);
        assert!(cancelled.is_cancelled());
        assert!(output.listeners.is_empty());
        output.publish(&vec![3; REPLAY_BYTES + 10]);
        assert_eq!(output.history.len(), REPLAY_BYTES);
        assert!(output.history.iter().all(|&b| b == 3));
    }
    #[test]
    fn resize_and_commands_are_bounded() {
        assert_eq!((size(-1, 10000).cols, size(-1, 10000).rows), (10, 300));
        assert!(
            shell_command(&Request {
                kind: "task".into(),
                command: " ".into(),
                ..Request::default()
            })
            .is_err()
        );
        assert!(
            shell_command(&Request {
                kind: "unexpected".into(),
                ..Request::default()
            })
            .is_err()
        );
    }
}
