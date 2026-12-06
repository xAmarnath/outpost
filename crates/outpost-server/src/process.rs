//! Bounded child processes. Both output streams are drained and process trees
//! are owned for the entire operation, including cancellation and client loss.
use crate::{Result, invalid};
use outpost_core::models::Settings;
use std::{collections::BTreeMap, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};
use tokio_util::sync::CancellationToken;

pub const OUTPUT_LIMIT: usize = 1 << 20;
pub struct CommandOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub code: i32,
    pub truncated: bool,
}
impl CommandOutput {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    pub fn success_text(self) -> Result<String> {
        if self.code != 0 {
            return Err(invalid(format!(
                "{}{} (exit {})",
                String::from_utf8_lossy(&self.stdout),
                String::from_utf8_lossy(&self.stderr),
                self.code
            )));
        }
        if self.truncated {
            return Err(invalid("command output exceeded 1 MiB; narrow the request"));
        }
        Ok(self.text())
    }
}

pub fn environment(settings: &Settings) -> BTreeMap<String, String> {
    let normalize = |key: String| {
        if cfg!(windows) {
            key.to_ascii_uppercase()
        } else {
            key
        }
    };
    let mut env: BTreeMap<_, _> = std::env::vars().map(|(k, v)| (normalize(k), v)).collect();
    // Child tools do not need host authentication or relay credentials.
    env.retain(|name, _| !name.to_ascii_uppercase().starts_with("WFY_"));
    for (k, v) in &settings.env {
        env.insert(normalize(k.clone()), v.clone());
    }
    for key in ["CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "CODEX_THREAD_ID"] {
        env.remove(key);
    }
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    env.insert("GH_PROMPT_DISABLED".into(), "1".into());
    env.insert("GH_PAGER".into(), "cat".into());
    env.insert("NO_COLOR".into(), "1".into());
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    if !settings.git_name.is_empty() {
        env.insert("GIT_AUTHOR_NAME".into(), settings.git_name.clone());
        env.insert("GIT_COMMITTER_NAME".into(), settings.git_name.clone());
    }
    if !settings.git_email.is_empty() {
        env.insert("GIT_AUTHOR_EMAIL".into(), settings.git_email.clone());
        env.insert("GIT_COMMITTER_EMAIL".into(), settings.git_email.clone());
    }
    env
}

async fn collect(mut stream: impl AsyncRead + Unpin) -> std::io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    let mut truncated = false;
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let take = n.min(OUTPUT_LIMIT.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&chunk[..take]);
        truncated |= take != n;
    }
    Ok((bytes, truncated))
}

pub async fn run(
    dir: &Path,
    program: &str,
    args: &[String],
    settings: &Settings,
    extra_env: &[(&str, &str)],
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<CommandOutput> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(environment(settings))
        .envs(extra_env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    #[cfg(windows)]
    let owner = ProcessTree::from_child(&child)?;
    #[cfg(unix)]
    let owner = ProcessTree::new(
        child
            .id()
            .ok_or_else(|| invalid("child has no process ID"))?,
    )?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| invalid("missing child stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| invalid("missing child stderr"))?;
    let execution = async {
        let (status, out, err) = tokio::try_join!(child.wait(), collect(stdout), collect(stderr))?;
        Ok::<_, std::io::Error>(CommandOutput {
            stdout: out.0,
            stderr: err.0,
            code: status.code().unwrap_or(-1),
            truncated: out.1 || err.1,
        })
    };
    let result = tokio::select! {
        value = tokio::time::timeout(timeout, execution) => match value {
            Ok(value) => value.map_err(Into::into),
            Err(_) => Err(invalid("command timed out; its process tree was stopped")),
        },
        _ = cancel.cancelled() => Err(invalid("host is stopping; command cancelled")),
    };
    drop(owner);
    if result.is_err() {
        let _ = child.kill().await;
    }
    result
}

#[cfg(unix)]
pub struct ProcessTree(u32);
#[cfg(unix)]
impl ProcessTree {
    pub fn new(pid: u32) -> std::io::Result<Self> {
        Ok(Self(pid))
    }
}
#[cfg(unix)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        // SAFETY: negative PID addresses only the process group created above.
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
pub struct ProcessTree(windows_sys::Win32::Foundation::HANDLE);
#[cfg(windows)]
unsafe impl Send for ProcessTree {}
#[cfg(windows)]
impl ProcessTree {
    pub fn new(pid: u32) -> std::io::Result<Self> {
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::*};
        // SAFETY: the handle is checked and closed after assignment.
        unsafe {
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if process.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let result = Self::attach(process);
            CloseHandle(process);
            result
        }
    }
    pub fn from_child(child: &tokio::process::Child) -> std::io::Result<Self> {
        let process = child
            .raw_handle()
            .ok_or_else(|| std::io::Error::other("child has no process handle"))?;
        // SAFETY: child owns this live process handle for the call.
        unsafe { Self::attach(process) }
    }
    /// Attach a process to a job that kills its descendants when dropped.
    ///
    /// # Safety
    /// `process` must be a live process handle with SET_QUOTA and TERMINATE
    /// access, kept open for the duration of this call.
    pub unsafe fn attach(process: windows_sys::Win32::Foundation::HANDLE) -> std::io::Result<Self> {
        use windows_sys::Win32::{Foundation::CloseHandle, System::JobObjects::*};
        // SAFETY: all structures have the SDK layout, handles are checked and
        // ownership of the job handle transfers into Self only after assignment.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) == 0
            {
                let error = std::io::Error::last_os_error();
                CloseHandle(job);
                return Err(error);
            }
            let assigned = AssignProcessToJobObject(job, process);
            if assigned == 0 {
                let error = std::io::Error::last_os_error();
                CloseHandle(job);
                return Err(error);
            }
            Ok(Self(job))
        }
    }
}
#[cfg(windows)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}
