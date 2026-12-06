//! Durable CLI conversations; requests are idempotent and replies outlive HTTP clients.
use crate::{AppState, Result, conflict, invalid, process};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use outpost_core::{
    error::Error,
    fs::{Workspace, atomic_write},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize, Deserialize)]
pub struct Message {
    id: String,
    role: String,
    text: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chat {
    id: String,
    provider: String,
    project: String,
    title: String,
    thread_id: String,
    mode: String,
    updated: u64,
    running: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    error: String,
    messages: Vec<Message>,
    #[serde(skip)]
    cancel: Option<CancellationToken>,
    #[serde(skip)]
    stream_id: String,
    #[serde(skip)]
    last_save: Option<Instant>,
}
pub struct AssistantState {
    chats: Mutex<HashMap<String, Chat>>,
}
impl AssistantState {
    pub fn load(workspace: &Workspace) -> Result<Self> {
        workspace.root().create_dir_all(".wfy/chats")?;
        let dir = workspace.root().open_dir(".wfy/chats")?;
        let mut chats = HashMap::new();
        for entry in dir.entries()? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.file_type()?.is_file()
                || !name.starts_with("chat-")
                || !name.ends_with(".json")
                || entry.metadata()?.len() > 4 << 20
            {
                continue;
            }
            let Ok(mut chat) = serde_json::from_slice::<Chat>(&dir.read(&name)?) else {
                continue;
            };
            if !outpost_core::validation::project_name(&chat.id)
                || name != format!("{}.json", chat.id)
            {
                continue;
            }
            if chat.running {
                chat.running = false;
                chat.status.clear();
                chat.error = "Hosting stopped during this reply. Send another message to resume the saved conversation.".into();
            }
            chats.insert(chat.id.clone(), chat);
        }
        Ok(Self {
            chats: Mutex::new(chats),
        })
    }
    pub async fn drain(&self) {
        loop {
            if !self
                .chats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .any(|c| c.running)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/ai/providers", get(providers))
        .route("/api/ai/chats", get(list).post(create))
        .route("/api/ai/chats/{id}", get(detail).delete(delete))
        .route("/api/ai/chats/{id}/message", post(message))
        .route("/api/ai/chats/{id}/stop", post(stop))
}
fn save(s: &AppState, c: &mut Chat) -> Result<()> {
    c.updated = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let bytes = serde_json::to_vec(c)?;
    if bytes.len() > 4 << 20 {
        return Err(conflict(
            "conversation display history reached 4 MiB; start another chat or resume its ID in the host CLI",
        ));
    }
    atomic_write(
        &s.workspace.root().open_dir(".wfy/chats")?,
        &format!("{}.json", c.id),
        &bytes,
        true,
    )?;
    c.last_save = Some(Instant::now());
    Ok(())
}
fn missing() -> crate::ApiError {
    Error::NotFound("conversation not found".into()).into()
}
fn valid_thread(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.into();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[Output shortened]", &text[..end])
}
#[derive(Deserialize, Default)]
struct ListQuery {
    #[serde(default)]
    project: String,
}
async fn list(State(s): State<Arc<AppState>>, Query(q): Query<ListQuery>) -> Json<Value> {
    let chats = s.assistants.chats.lock().unwrap_or_else(|e| e.into_inner());
    let mut items: Vec<_> = chats
        .values()
        .filter(|c| q.project.is_empty() || c.project == q.project)
        .cloned()
        .collect();
    items.sort_by_key(|c| std::cmp::Reverse(c.updated));
    let values: Vec<_> = items
        .into_iter()
        .map(|c| {
            let mut v = json!(c);
            v["messages"] = Value::Null;
            v
        })
        .collect();
    Json(json!(values))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Create {
    project: String,
    provider: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    thread_id: String,
    #[serde(default)]
    mode: String,
}
async fn create(State(s): State<Arc<AppState>>, Json(q): Json<Create>) -> Result<Json<Chat>> {
    if !["codex", "claude"].contains(&q.provider.as_str()) {
        return Err(invalid("choose Codex or Claude"));
    }
    s.project_path(&q.project)?;
    if !q.thread_id.is_empty() && !valid_thread(&q.thread_id) {
        return Err(invalid("invalid conversation ID"));
    }
    let mode = if q.mode.is_empty() {
        "workspace-write".into()
    } else {
        q.mode
    };
    if !["workspace-write", "read-only"].contains(&mode.as_str()) {
        return Err(invalid("invalid assistant mode"));
    }
    let mut chats = s.assistants.chats.lock().unwrap_or_else(|e| e.into_inner());
    if s.shutdown.is_cancelled() {
        return Err(conflict("host is stopping"));
    }
    if chats.len() >= 256 {
        return Err(conflict(
            "remove an old chat before creating more (256 chat limit)",
        ));
    }
    let title = if q.title.trim().is_empty() {
        format!(
            "{} · {}",
            if q.provider == "codex" {
                "Codex"
            } else {
                "Claude"
            },
            q.project
        )
    } else {
        clip(q.title.trim(), 160)
    };
    let mut c = Chat {
        id: format!("chat-{}", outpost_core::fs::random_id()),
        provider: q.provider,
        project: q.project,
        title,
        thread_id: q.thread_id,
        mode,
        updated: 0,
        running: false,
        status: String::new(),
        error: String::new(),
        messages: Vec::new(),
        cancel: None,
        stream_id: String::new(),
        last_save: None,
    };
    save(&s, &mut c)?;
    chats.insert(c.id.clone(), c.clone());
    Ok(Json(c))
}
async fn detail(State(s): State<Arc<AppState>>, Path(id): Path<String>) -> Result<Json<Chat>> {
    Ok(Json(
        s.assistants
            .chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
            .ok_or_else(missing)?,
    ))
}
async fn stop(State(s): State<Arc<AppState>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let chats = s.assistants.chats.lock().unwrap_or_else(|e| e.into_inner());
    let c = chats.get(&id).ok_or_else(missing)?;
    if let Some(cancel) = &c.cancel {
        cancel.cancel();
    }
    Ok(Json(json!({"ok":true})))
}
async fn delete(State(s): State<Arc<AppState>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let mut chats = s.assistants.chats.lock().unwrap_or_else(|e| e.into_inner());
    let c = chats.get(&id).ok_or_else(missing)?;
    if c.running {
        return Err(conflict("stop the reply before removing this chat"));
    }
    s.workspace
        .root()
        .remove_file(format!(".wfy/chats/{}.json", c.id))?;
    chats.remove(&id);
    Ok(Json(json!({"ok":true})))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Prompt {
    message: String,
    request_id: String,
}
async fn message(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(q): Json<Prompt>,
) -> Result<Json<Chat>> {
    if q.message.trim().is_empty() || q.message.len() > 64 << 10 || !valid_thread(&q.request_id) {
        return Err(invalid("send a message up to 64 KiB with a request ID"));
    }
    let mut chats = s.assistants.chats.lock().unwrap_or_else(|e| e.into_inner());
    let c = chats.get(&id).ok_or_else(missing)?;
    if let Some(existing) = c
        .messages
        .iter()
        .find(|m| m.role == "user" && m.id == q.request_id)
    {
        if existing.text != q.message {
            return Err(conflict(
                "request ID already belongs to a different message",
            ));
        }
        return Ok(Json(c.clone()));
    }
    if s.shutdown.is_cancelled() {
        return Err(conflict("host is stopping"));
    }
    if chats.values().any(|other| {
        other.running
            && (other.project == c.project
                || !c.thread_id.is_empty()
                    && c.provider == other.provider
                    && c.thread_id == other.thread_id)
    }) {
        return Err(conflict(
            "another assistant is running in this workspace or conversation; stop it first",
        ));
    }
    if chats.values().filter(|c| c.running).count() >= 4 {
        return Err(conflict("four assistants are already running"));
    }
    if c.messages.len() >= 1500 {
        return Err(conflict(
            "chat display history is full; resume its conversation ID in a new chat",
        ));
    }
    s.project_path(&c.project)?;
    let environment = tool_environment(&s.config());
    let path = tool_path(&c.provider, &environment)?;
    let c = chats.get_mut(&id).ok_or_else(missing)?;
    let before = c.clone();
    c.running = true;
    c.status = format!("Starting {}", c.provider);
    c.error.clear();
    c.stream_id.clear();
    let cancel = s.shutdown.child_token();
    c.cancel = Some(cancel.clone());
    c.messages.push(Message {
        id: q.request_id.clone(),
        role: "user".into(),
        text: q.message.clone(),
    });
    if let Err(e) = save(&s, c) {
        *c = before;
        return Err(e);
    }
    let response = c.clone();
    let state = s.clone();
    tokio::spawn(async move {
        run(state, response.clone(), path, environment, q, cancel).await;
    });
    Ok(Json(c.clone()))
}

pub fn tool_environment(settings: &outpost_core::models::Settings) -> BTreeMap<String, String> {
    let mut env = process::environment(settings);
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_default();
    let mut paths: Vec<_> = env
        .get("PATH")
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    paths.extend([home.join(".local/bin"), home.join("go/bin")]);
    if cfg!(windows) {
        paths.push(PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("npm"));
        paths.push(home.join("scoop/shims"));
    } else {
        paths.extend([
            PathBuf::from("/usr/local/bin"),
            home.join(".npm-global/bin"),
        ]);
    }
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| {
        p.is_absolute()
            && seen.insert(if cfg!(windows) {
                p.to_string_lossy().to_lowercase()
            } else {
                p.to_string_lossy().into_owned()
            })
    });
    if let Ok(path) = std::env::join_paths(paths) {
        env.insert("PATH".into(), path.to_string_lossy().into_owned());
    }
    env
}
fn tool_path(provider: &str, env: &BTreeMap<String, String>) -> Result<PathBuf> {
    let override_key = format!("OUTPOST_{}_PATH", provider.to_uppercase());
    let candidates: Vec<PathBuf> =
        if let Some(path) = env.get(&override_key).filter(|v| !v.is_empty()) {
            vec![path.into()]
        } else {
            let suffixes: &[&str] = if cfg!(windows) {
                &[".exe", ".cmd", ".bat", ".ps1"]
            } else {
                &[""]
            };
            std::env::split_paths(env.get("PATH").map(String::as_str).unwrap_or_default())
                .filter(|p| p.is_absolute())
                .flat_map(|p| {
                    suffixes
                        .iter()
                        .map(move |suffix| p.join(format!("{provider}{suffix}")))
                })
                .collect()
        };
    for path in candidates {
        if !path.is_absolute() {
            continue;
        }
        if let Ok(metadata) = std::fs::metadata(&path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o111 == 0 {
                    continue;
                }
            }
            if metadata.is_file() {
                return Ok(path);
            }
        }
    }
    Err(conflict(format!(
        "{provider} is not installed or not on the host PATH. Install it for the hosting user, or set {override_key} in Git & environment."
    )))
}
fn command(path: &std::path::Path, args: &[String]) -> Command {
    #[cfg(windows)]
    {
        let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
        let line = format!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [Console]::OutputEncoding; Remove-Item Env:CLAUDECODE,Env:CLAUDE_CODE_ENTRYPOINT,Env:CODEX_THREAD_ID -ErrorAction SilentlyContinue; & {} {}; exit $LASTEXITCODE",
            quote(&path.to_string_lossy()),
            args.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ")
        );
        let mut c = Command::new("powershell.exe");
        c.args(["-NoLogo", "-ExecutionPolicy", "Bypass", "-Command", &line])
            .creation_flags(0x08000000);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new(path);
        c.args(args).process_group(0);
        c
    }
}
fn arguments(c: &Chat) -> Vec<String> {
    let mut args: Vec<String> = if c.provider == "codex" {
        ["-a", "never", "-s", &c.mode, "exec", "--json"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    } else {
        [
            "--print",
            "--verbose",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--permission-mode",
            if c.mode == "read-only" {
                "plan"
            } else {
                "acceptEdits"
            },
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    };
    if !c.thread_id.is_empty() {
        args.extend([
            if c.provider == "codex" {
                "resume"
            } else {
                "--resume"
            }
            .into(),
            c.thread_id.clone(),
        ]);
    }
    if c.provider == "codex" {
        args.push("-".into());
    }
    args
}
async fn run(
    s: Arc<AppState>,
    c: Chat,
    path: PathBuf,
    env: BTreeMap<String, String>,
    prompt: Prompt,
    cancel: CancellationToken,
) {
    let result = tokio::time::timeout(
        Duration::from_secs(1800),
        execute(&s, &c, &path, env, &prompt, cancel.clone()),
    )
    .await;
    let mut chats = s.assistants.chats.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = chats.get_mut(&c.id) else {
        return;
    };
    c.running = false;
    c.status.clear();
    c.cancel = None;
    if c.error.is_empty() {
        c.error = match result {
            Ok(Ok(())) => String::new(),
            Ok(Err(e)) => e.0.to_string(),
            Err(_) => {
                "Reply timed out. The saved conversation can be resumed with your next message."
                    .into()
            }
        };
    }
    cancel.cancel();
    if let Err(e) = save(&s, c) {
        c.error = format!("Could not save conversation: {}", e.0);
    }
}
async fn execute(
    s: &AppState,
    chat: &Chat,
    path: &std::path::Path,
    env: BTreeMap<String, String>,
    prompt: &Prompt,
    cancel: CancellationToken,
) -> Result<()> {
    let mut cmd = command(path, &arguments(chat));
    cmd.current_dir(s.project_path(&chat.project)?)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    #[cfg(windows)]
    let _owner = process::ProcessTree::from_child(&child)?;
    #[cfg(unix)]
    let _owner =
        process::ProcessTree::new(child.id().ok_or_else(|| invalid("missing child PID"))?)?;
    let mut stdin = child.stdin.take().ok_or_else(|| invalid("missing stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| invalid("missing stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| invalid("missing stderr"))?;
    let execution = async {
        let input = async move {
            stdin.write_all(prompt.message.as_bytes()).await?;
            stdin.shutdown().await?;
            // Pipe shutdown is not an EOF on every platform. Close the owned
            // handle before waiting for CLIs that read the complete prompt.
            drop(stdin);
            Ok::<_, std::io::Error>(())
        };
        let output = async {
            let mut reader = BufReader::new(stdout);
            let mut received = false;
            loop {
                let mut line = Vec::new();
                // take() bounds allocation before a malicious or faulty CLI emits a newline.
                let n = (&mut reader)
                    .take((2 << 20) + 1)
                    .read_until(b'\n', &mut line)
                    .await?;
                if n == 0 {
                    break;
                }
                if line.len() > 2 << 20 {
                    return Err(std::io::Error::other("assistant JSON event exceeds 2 MiB"));
                }
                if let Ok(event) = serde_json::from_slice::<Value>(&line) {
                    received = true;
                    let mut chats = s.assistants.chats.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(c) = chats.get_mut(&chat.id) {
                        event_update(s, c, &event, &prompt.request_id);
                    }
                }
            }
            Ok(received)
        };
        let errors = async {
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let n = stderr.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                let take = n.min((1usize << 20).saturating_sub(bytes.len()));
                bytes.extend_from_slice(&chunk[..take]);
            }
            Ok::<_, std::io::Error>(bytes)
        };
        let (_, received, errors, status) = tokio::try_join!(input, output, errors, child.wait())?;
        if !status.success() {
            return Err(invalid(format!(
                "{}: {}",
                chat.provider,
                clip(&String::from_utf8_lossy(&errors), 3000)
            )));
        }
        if !received {
            return Err(invalid(
                "The CLI returned no conversation events. Check its installation and sign-in on the host.",
            ));
        }
        Ok(())
    };
    tokio::select! { result = execution => result, _ = cancel.cancelled() => Err(invalid("Reply stopped. The saved conversation can be resumed with your next message.")) }
}

fn put(c: &mut Chat, turn: &str, id: &str, role: &str, text: &str) {
    if text.is_empty() {
        return;
    }
    let id = format!("{turn}:{id}");
    let text = clip(text, 128 << 10);
    if let Some(message) = c.messages.iter_mut().find(|m| m.id == id) {
        message.text = text;
    } else if c.messages.len() < 1800 {
        c.messages.push(Message {
            id,
            role: role.into(),
            text,
        });
    }
}
fn string<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
fn thread(c: &mut Chat, id: &str) {
    if !valid_thread(id) {
        return;
    }
    if !c.thread_id.is_empty() && c.thread_id != id {
        c.error = format!(
            "{} returned a different conversation ID; reply stopped.",
            c.provider
        );
        if let Some(cancel) = &c.cancel {
            cancel.cancel();
        }
    } else {
        c.thread_id = id.into();
    }
}
fn event_update(s: &AppState, c: &mut Chat, event: &Value, turn: &str) {
    let previous = c.thread_id.clone();
    if c.provider == "codex" {
        match string(event, "type") {
            "thread.started" => {
                c.status = "Connected to Codex; waiting for its reply".into();
                thread(c, string(event, "thread_id"));
            }
            "item.started" | "item.updated" | "item.completed" => {
                let item = &event["item"];
                let id = string(item, "id");
                match string(item, "type") {
                    "agent_message" => {
                        c.status = "Writing a reply".into();
                        put(c, turn, id, "assistant", string(item, "text"));
                    }
                    "command_execution" => {
                        c.status = "Running a command on the host".into();
                        put(
                            c,
                            turn,
                            id,
                            "tool",
                            &format!(
                                "{}\n{}",
                                string(item, "command"),
                                string(item, "aggregated_output")
                            ),
                        );
                    }
                    "file_change" => put(
                        c,
                        turn,
                        id,
                        "tool",
                        &format!("File changes\n{}", item["changes"]),
                    ),
                    "error" => c.error = string(item, "message").into(),
                    _ => {}
                }
            }
            "turn.failed" => c.error = string(&event["error"], "message").into(),
            "error" => c.error = string(event, "message").into(),
            _ => {}
        }
    } else {
        thread(c, string(event, "session_id"));
        match string(event, "type") {
            "system" => match string(event, "subtype") {
                "init" => c.status = "Connected to Claude; waiting for its reply".into(),
                "api_retry" => c.status = "Claude is retrying the provider request".into(),
                _ => {}
            },
            "stream_event" => {
                let inner = &event["event"];
                if string(inner, "type") == "message_start" {
                    c.stream_id = string(&inner["message"], "id").into();
                }
                if string(inner, "type") == "content_block_delta" && !c.stream_id.is_empty() {
                    let text = string(&inner["delta"], "text");
                    if !text.is_empty() {
                        let id = format!("{}{}", c.stream_id, inner["index"].as_u64().unwrap_or(0));
                        let prior = c
                            .messages
                            .iter()
                            .find(|m| m.id == format!("{turn}:{id}"))
                            .map(|m| m.text.as_str())
                            .unwrap_or_default();
                        let text = format!("{prior}{text}");
                        put(c, turn, &id, "assistant", &text);
                        c.status = "Writing a reply".into();
                    }
                }
            }
            "assistant" => {
                let message = &event["message"];
                if let Some(blocks) = message["content"].as_array() {
                    for (i, block) in blocks.iter().enumerate() {
                        let id = format!("{}{i}", string(message, "id"));
                        match string(block, "type") {
                            "text" => put(c, turn, &id, "assistant", string(block, "text")),
                            "tool_use" => put(
                                c,
                                turn,
                                &id,
                                "tool",
                                &format!("{}\n{}", string(block, "name"), block["input"]),
                            ),
                            _ => {}
                        }
                    }
                }
            }
            "result" => {
                if event["is_error"] == true {
                    c.error = string(event, "result").into();
                    if c.error.is_empty() {
                        c.error = event["errors"].to_string();
                    }
                }
                if event["permission_denials"]
                    .as_array()
                    .is_some_and(|v| !v.is_empty())
                {
                    put(
                        c,
                        turn,
                        "permissions",
                        "notice",
                        "Some tools need approval. Open this conversation in the host terminal to approve them, then continue here.",
                    );
                }
            }
            _ => {}
        }
    }
    if previous == c.thread_id
        && c.last_save
            .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
        && c.error.is_empty()
    {
        return;
    }
    if let Err(e) = save(s, c) {
        c.error = format!("Could not save conversation: {}", e.0);
        if let Some(cancel) = &c.cancel {
            cancel.cancel();
        }
    }
}
fn configured(env: &BTreeMap<String, String>) -> bool {
    let home = env.get("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(
            env.get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .cloned()
                .unwrap_or_default(),
        )
        .join(".codex")
    });
    let Ok(file) = std::fs::File::open(home.join("config.toml")) else {
        return false;
    };
    use std::io::Read;
    let mut text = String::new();
    if file.take((2 << 20) + 1).read_to_string(&mut text).is_err() || text.len() > 2 << 20 {
        return false;
    }
    let Ok(cfg) = text.parse::<toml::Value>() else {
        return false;
    };
    let profile = cfg
        .get("profile")
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    let name = cfg
        .get("profiles")
        .and_then(|v| v.get(profile))
        .and_then(|v| v.get("model_provider"))
        .or_else(|| cfg.get("model_provider"))
        .and_then(toml::Value::as_str)
        .unwrap_or("openai");
    if name == "openai" {
        return env.get("CODEX_API_KEY").is_some_and(|s| !s.is_empty());
    }
    let Some(provider) = cfg.get("model_providers").and_then(|v| v.get(name)) else {
        return false;
    };
    if provider
        .get("requires_openai_auth")
        .and_then(toml::Value::as_bool)
        == Some(true)
    {
        return false;
    }
    let key = provider
        .get("env_key")
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    key.is_empty()
        || env.get(key).is_some_and(|s| !s.is_empty())
        || provider
            .get("experimental_bearer_token")
            .and_then(toml::Value::as_str)
            .is_some_and(|s| !s.is_empty())
        || provider
            .get("http_headers")
            .and_then(toml::Value::as_table)
            .is_some_and(|t| !t.is_empty())
}
async fn providers(State(s): State<Arc<AppState>>) -> Json<Value> {
    let (codex, claude) = tokio::join!(provider(&s, "codex"), provider(&s, "claude"));
    Json(json!([codex, claude]))
}
async fn provider(s: &AppState, name: &str) -> Value {
    let env = tool_environment(&s.config());
    let Ok(path) = tool_path(name, &env) else {
        return json!({"id":name,"installed":false,"ready":false,"status":"Not installed"});
    };
    let args: Vec<String> = if name == "codex" {
        vec!["login".into(), "status".into()]
    } else {
        vec!["auth".into(), "status".into()]
    };
    // Probe through the same platform wrapper as replies so npm CLI shims and profiles work.
    let mut cmd = command(&path, &args);
    cmd.current_dir(s.workspace.root_path())
        .env_clear()
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let probe = async {
        let mut child = cmd.spawn()?;
        #[cfg(windows)]
        let _owner = process::ProcessTree::from_child(&child)?;
        #[cfg(unix)]
        let _owner = process::ProcessTree::new(
            child
                .id()
                .ok_or_else(|| std::io::Error::other("missing child PID"))?,
        )?;
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        async fn drain(
            reader: &mut (impl tokio::io::AsyncRead + Unpin),
        ) -> std::io::Result<Vec<u8>> {
            let mut output = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let n = reader.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                let take = n.min((1usize << 20).saturating_sub(output.len()));
                output.extend_from_slice(&chunk[..take]);
            }
            Ok(output)
        }
        let (status, mut out, err) =
            tokio::try_join!(child.wait(), drain(&mut stdout), drain(&mut stderr))?;
        out.extend_from_slice(&err);
        Ok::<_, std::io::Error>((status.success(), String::from_utf8_lossy(&out).into_owned()))
    };
    let result = tokio::select! { result = tokio::time::timeout(Duration::from_secs(12),probe) => result, _ = s.shutdown.cancelled() => return json!({"id":name,"installed":true,"ready":false,"status":"Host is stopping"}) };
    let mut ready = false;
    let mut status = "Sign in on the host, or use Sign in below";
    match result {
        Ok(Ok((success, text))) => {
            ready = if name == "claude" {
                serde_json::from_str::<Value>(&text)
                    .ok()
                    .is_some_and(|v| v["loggedIn"] == true)
                    && success
            } else {
                success
            };
            if name == "codex"
                && !ready
                && text.to_lowercase().contains("not logged in")
                && configured(&env)
            {
                ready = true;
                status = "Using host provider configuration";
            } else if ready {
                status = "Using laptop login";
            }
        }
        Err(_) => status = "Status check timed out; try a message or open the CLI",
        _ => {}
    }
    json!({"id":name,"installed":true,"ready":ready,"status":status})
}
