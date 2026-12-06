pub mod assistants;
pub mod files;
pub mod git;
pub mod process;
pub mod review;
pub mod sessions;

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use outpost_core::{
    error::Error,
    fs::{Workspace, atomic_write},
    models::Settings,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock, Weak},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct ApiError(pub Error);
pub type Result<T> = std::result::Result<T, ApiError>;
impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        Self(e)
    }
}
impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> Self {
        Self(Error::Io(e))
    }
}
impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        Self(Error::Json(e))
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.0.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(json!({"error":self.0.to_string()})),
        )
            .into_response()
    }
}
pub fn invalid(message: impl Into<String>) -> ApiError {
    Error::InvalidInput(message.into()).into()
}
pub fn conflict(message: impl Into<String>) -> ApiError {
    Error::Conflict(message.into()).into()
}

pub struct AppState {
    pub workspace: Workspace,
    pub settings: RwLock<Settings>,
    pub shutdown: CancellationToken,
    pub relay_status: RwLock<Value>,
    pub token: String,
    pub assistants: assistants::AssistantState,
    pub sessions: sessions::SessionState,
    locks: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
}
impl AppState {
    pub fn new(root: impl AsRef<Path>, token: String) -> Result<Arc<Self>> {
        if token.len() < 32 {
            return Err(invalid("WFY_TOKEN must contain at least 32 characters"));
        }
        std::fs::create_dir_all(&root)?;
        let workspace = Workspace::open(root)?;
        let mut settings = match workspace.root().read(".wfy/settings.json") {
            Ok(bytes) => serde_json::from_slice::<Settings>(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => return Err(e.into()),
        };
        settings.validate()?;
        let assistants = assistants::AssistantState::load(&workspace)?;
        Ok(Arc::new(Self {
            workspace,
            settings: RwLock::new(settings.persisted()),
            shutdown: CancellationToken::new(),
            relay_status: RwLock::new(json!({"state":"disabled"})),
            token,
            assistants,
            sessions: sessions::SessionState::new(),
            locks: Mutex::new(HashMap::new()),
        }))
    }
    pub fn config(&self) -> Settings {
        self.settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub async fn project_lock(&self, project: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, lock| lock.strong_count() > 0);
            let key = if cfg!(windows) {
                project.to_ascii_lowercase()
            } else {
                project.to_owned()
            };
            if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(AsyncMutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }
    pub fn project_path(&self, project: &str) -> Result<PathBuf> {
        self.workspace.project(project)?;
        Ok(self.workspace.root_path().join(project))
    }
    pub async fn run(
        &self,
        project: &str,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<process::CommandOutput> {
        let dir = if project.is_empty() {
            self.workspace.root_path().to_owned()
        } else {
            self.project_path(project)?
        };
        process::run(
            &dir,
            program,
            args,
            &self.config(),
            &[],
            timeout,
            self.shutdown.child_token(),
        )
        .await
    }
    pub async fn git(&self, project: &str, args: &[&str]) -> Result<String> {
        self.run(
            project,
            "git",
            &args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            Duration::from_secs(90),
        )
        .await?
        .success_text()
    }
    pub async fn branch(&self, project: &str) -> Result<String> {
        Ok(self
            .git(project, &["branch", "--show-current"])
            .await?
            .trim()
            .into())
    }
    pub async fn workspace_ref(&self, project: &str) -> Result<String> {
        let branch = self.branch(project).await?;
        if !branch.is_empty() {
            return Ok(branch);
        }
        Ok(format!(
            "detached:{}",
            self.git(project, &["rev-parse", "--verify", "HEAD"])
                .await?
                .trim()
        ))
    }
    pub async fn is_migration(&self, project: &str) -> Result<bool> {
        let metadata = self
            .git(project, &["config", "--worktree", "--get", "wfy.migration"])
            .await
            .unwrap_or_default();
        Ok(metadata.trim() == "true"
            || self.branch(project).await? == self.config().migration_branch)
    }
    pub fn protected(&self, branch: &str) -> bool {
        matches!(branch, "main" | "master") || self.config().protected.iter().any(|s| s == branch)
    }
    pub fn save_settings(&self, settings: Settings) -> Result<()> {
        let dir = self.workspace.root().open_dir(".wfy")?;
        atomic_write(
            &dir,
            "settings.json",
            &serde_json::to_vec_pretty(&settings.persisted())?,
            true,
        )?;
        *self.settings.write().unwrap_or_else(|e| e.into_inner()) = settings.persisted();
        Ok(())
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/host/stop", post(stop))
        .merge(files::router())
        .merge(git::router())
        .merge(review::router())
        .merge(assistants::router())
        .merge(sessions::router())
        .layer(DefaultBodyLimit::max(13 << 20))
        .layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .with_state(state)
}
async fn health(State(s): State<Arc<AppState>>) -> Json<Value> {
    Json(
        json!({"version":env!("CARGO_PKG_VERSION"),"status":"ready","platform":std::env::consts::OS,"shell":if cfg!(windows) {"PowerShell"} else {"Bash"},"sshEnabled":std::env::var("WFY_SSH_LISTEN").is_ok_and(|s| !s.is_empty()),"relay":s.relay_status.read().unwrap_or_else(|e|e.into_inner()).clone()}),
    )
}
async fn stop(State(s): State<Arc<AppState>>) -> Json<Value> {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        s.shutdown.cancel();
    });
    Json(json!({"ok":true}))
}
async fn authenticate(
    State(s): State<Arc<AppState>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let supplied = request
        .headers()
        .get("authorization")
        .map(|v| v.as_bytes())
        .unwrap_or_default();
    let expected = format!("Bearer {}", s.token);
    let mut response = if !bool::from(supplied.ct_eq(expected.as_bytes())) {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Unauthorized"})),
        )
            .into_response()
    } else if request.headers().contains_key("origin") {
        (
            StatusCode::FORBIDDEN,
            Json(json!({"error":"Cross-origin requests forbidden"})),
        )
            .into_response()
    } else {
        let limit = if request.uri().path() == "/api/file" {
            13 << 20
        } else {
            3 << 20
        };
        let (parts, body) = request.into_parts();
        match tokio::time::timeout(Duration::from_secs(15), axum::body::to_bytes(body, limit)).await
        {
            Ok(Ok(bytes)) => {
                next.run(Request::from_parts(parts, Body::from(bytes)))
                    .await
            }
            Ok(Err(_)) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"error":"request body exceeds the allowed size"})),
            )
                .into_response(),
            Err(_) => (
                StatusCode::REQUEST_TIMEOUT,
                Json(json!({"error":"request body timed out"})),
            )
                .into_response(),
        }
    };
    // Axum extractor failures are plain text by default. Keep the API error
    // contract uniform, including malformed JSON, query strings and paths.
    if response.status().is_client_error()
        && !response
            .headers()
            .get("content-type")
            .is_some_and(|v| v.as_bytes().starts_with(b"application/json"))
    {
        let status = if response.status() == StatusCode::UNPROCESSABLE_ENTITY {
            StatusCode::BAD_REQUEST
        } else {
            response.status()
        };
        let bytes = axum::body::to_bytes(response.into_body(), 64 << 10)
            .await
            .unwrap_or_default();
        response = (
            status,
            Json(json!({"error":String::from_utf8_lossy(&bytes)})),
        )
            .into_response();
    }
    response
        .headers_mut()
        .insert("x-content-type-options", "nosniff".parse().unwrap());
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    response
}
