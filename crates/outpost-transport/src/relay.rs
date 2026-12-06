use crate::{
    host::{serve_connection, ssh_config},
    identity::{load_or_create, require_token, token_matches},
    registry::{Registration, Registry},
    websocket,
};
use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use russh::{
    Disconnect,
    server::{self, Auth},
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    env, fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

pub struct RelayConfig {
    pub control: SocketAddr,
    pub public: SocketAddr,
    pub http: Option<SocketAddr>,
    pub identity: PathBuf,
    pub registry: PathBuf,
    pub token: String,
}

impl RelayConfig {
    pub fn from_env() -> Result<Self> {
        let identity: PathBuf = env::var("OUTPOST_RELAY_IDENTITY")
            .unwrap_or("/var/lib/outpost-relay/host_ed25519".into())
            .into();
        let registry = env::var("OUTPOST_RELAY_REGISTRY")
            .map(PathBuf::from)
            .unwrap_or_else(|_| identity.with_file_name("hosts.json"));
        let token = fs::read_to_string(
            env::var("OUTPOST_RELAY_TOKEN_FILE").context("OUTPOST_RELAY_TOKEN_FILE is required")?,
        )?
        .trim()
        .to_owned();
        require_token(&token)?;
        Ok(Self {
            control: env::var("OUTPOST_RELAY_CONTROL")
                .unwrap_or("0.0.0.0:8443".into())
                .parse()?,
            public: env::var("OUTPOST_RELAY_PUBLIC")
                .unwrap_or("0.0.0.0:2223".into())
                .parse()?,
            http: env::var("OUTPOST_RELAY_HTTP")
                .ok()
                .filter(|value| !value.is_empty())
                .map(|value| value.parse())
                .transpose()?,
            identity,
            registry,
            token,
        })
    }
}

pub struct RelayService {
    pub control_address: SocketAddr,
    pub http_address: Option<SocketAddr>,
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

struct RelayState {
    ssh: Arc<server::Config>,
    token: String,
    public: SocketAddr,
    registry: Mutex<Registry>,
    cancel: CancellationToken,
    controls: Arc<Semaphore>,
    phones: Arc<Semaphore>,
}
impl Drop for RelayService {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl RelayService {
    pub async fn start(config: RelayConfig) -> Result<Self> {
        require_token(&config.token)?;
        let key = load_or_create(&config.identity)?;
        let registry = Registry::load(config.registry)?;
        let control = TcpListener::bind(config.control).await?;
        let control_address = control.local_addr()?;
        let http = match config.http {
            Some(address) => Some(TcpListener::bind(address).await?),
            None => None,
        };
        let http_address = http
            .as_ref()
            .map(|listener| listener.local_addr())
            .transpose()?;
        let cancel = CancellationToken::new();
        let state = Arc::new(RelayState {
            ssh: ssh_config(key, "SSH-2.0-OutpostRelay_0.5.0", Duration::from_secs(75)),
            token: config.token,
            public: config.public,
            registry: Mutex::new(registry),
            cancel: cancel.clone(),
            controls: Arc::new(Semaphore::new(32)),
            phones: Arc::new(Semaphore::new(32)),
        });
        let mut tasks = Vec::new();
        let tcp_state = state.clone();
        tasks.push(tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    _ = tcp_state.cancel.cancelled() => break,
                    Some(_) = connections.join_next(), if !connections.is_empty() => {},
                    incoming = control.accept() => {
                        let Ok((stream, _)) = incoming else { break; };
                        let Ok(permit) = tcp_state.controls.clone().try_acquire_owned() else { continue; };
                        let state = tcp_state.clone();
                        connections.spawn(async move { let _permit = permit; state.accept(stream).await; });
                    }
                }
            }
            tcp_state.cancel.cancel();
            while connections.join_next().await.is_some() {}
        }));
        if let Some(listener) = http {
            let router = Router::new()
                .route("/discover", post(discover))
                .route("/laptop", get(laptop))
                .route("/phone", get(phone))
                .layer(DefaultBodyLimit::max(8192))
                .with_state(state.clone());
            let shutdown = cancel.clone();
            tasks.push(tokio::spawn(async move {
                if let Err(error) = axum::serve(listener, router)
                    .with_graceful_shutdown(shutdown.cancelled_owned())
                    .await
                {
                    tracing::error!(%error, "Relay HTTP listener failed");
                }
            }));
        }
        let checkpoint = state.clone();
        tasks.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(20));
            loop {
                tokio::select! { _ = checkpoint.cancel.cancelled() => break, _ = interval.tick() => {} }
                if let Err(error) = checkpoint.registry.lock().unwrap_or_else(|e| e.into_inner()).checkpoint() { tracing::error!(%error, "Could not checkpoint host registry; will retry"); }
            }
            if let Err(error) = checkpoint.registry.lock().unwrap_or_else(|e| e.into_inner()).checkpoint() { tracing::error!(%error, "Could not save host registry on shutdown"); }
        }));
        Ok(Self {
            control_address,
            http_address,
            cancel,
            tasks,
        })
    }
    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        for mut task in self.tasks.drain(..) {
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

impl RelayState {
    async fn accept<S>(self: Arc<Self>, stream: S)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        let authenticated = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.child_token();
        let handler = RelayConnection {
            owner: NEXT_OWNER.fetch_add(1, Ordering::Relaxed),
            state: self.clone(),
            registered: None,
            forward: None,
            cancel: cancel.clone(),
            authenticated: authenticated.clone(),
        };
        if let Err(error) =
            serve_connection(stream, self.ssh.clone(), handler, authenticated, cancel).await
        {
            tracing::debug!(%error, "Relay control connection ended");
        }
    }
}

struct Forward {
    address: SocketAddr,
    cancel: CancellationToken,
}
struct RelayConnection {
    owner: u64,
    state: Arc<RelayState>,
    registered: Option<String>,
    forward: Option<Forward>,
    cancel: CancellationToken,
    authenticated: Arc<AtomicBool>,
}
impl Drop for RelayConnection {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(id) = &self.registered
            && let Err(error) = self
                .state
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .offline(self.owner, id)
        {
            tracing::error!(%error, "Could not save disconnected host; checkpoint will retry");
        }
    }
}

impl server::Handler for RelayConnection {
    type Error = anyhow::Error;
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth> {
        Ok(
            if user == "laptop" && token_matches(&self.state.token, password) {
                Auth::Accept
            } else {
                Auth::reject()
            },
        )
    }
    async fn auth_succeeded(&mut self, _: &mut server::Session) -> Result<()> {
        self.authenticated.store(true, Ordering::Release);
        Ok(())
    }
    async fn global_request(
        &mut self,
        name: &str,
        payload: &[u8],
        session: &mut server::Session,
    ) -> Result<bool> {
        match name {
            "keepalive@openssh.com" => {
                if let Some(id) = &self.registered {
                    self.state
                        .registry
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .heartbeat(self.owner, id);
                }
                Ok(true)
            }
            "outpost-register@v1"
                if self.registered.is_none()
                    && self.forward.is_none()
                    && payload.len() <= 24576 =>
            {
                let Ok(registration) = serde_json::from_slice::<Registration>(payload) else {
                    return Ok(false);
                };
                let Some(session_id) = session.session_id() else {
                    return Ok(false);
                };
                match self
                    .state
                    .registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .register(self.owner, &registration, session_id)
                {
                    Ok(id) => {
                        self.registered = Some(id);
                        Ok(true)
                    }
                    Err(error) => {
                        tracing::debug!(%error, "Host registration rejected");
                        Ok(false)
                    }
                }
            }
            _ => Ok(false),
        }
    }
    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut server::Session,
    ) -> Result<bool> {
        if self.forward.is_some() {
            return Ok(false);
        }
        let valid = if self.registered.is_some() {
            address == "127.0.0.1" && *port == 0
        } else {
            address == self.state.public.ip().to_string()
                && *port == u32::from(self.state.public.port())
        };
        if !valid {
            return Ok(false);
        }
        let Ok(listener) = TcpListener::bind((address, *port as u16)).await else {
            return Ok(false);
        };
        let allocated = listener.local_addr()?;
        *port = u32::from(allocated.port());
        if let Some(id) = &self.registered {
            self.state
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .online(self.owner, id, Some(allocated));
        }
        let cancel = self.cancel.child_token();
        self.forward = Some(Forward {
            address: allocated,
            cancel: cancel.clone(),
        });
        let handle = session.handle();
        tokio::spawn(async move {
            let slots = Arc::new(Semaphore::new(32));
            let mut tasks = JoinSet::new();
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                    incoming = listener.accept() => {
                        let Ok((mut phone, origin)) = incoming else { break; };
                        let Ok(permit) = slots.clone().try_acquire_owned() else { continue; };
                        let handle = handle.clone();
                        let cancel = cancel.clone();
                        tasks.spawn(async move {
                            let _permit = permit;
                            let opened = tokio::select! {
                                _ = cancel.cancelled() => return,
                                result = tokio::time::timeout(Duration::from_secs(10), handle.channel_open_forwarded_tcpip(allocated.ip().to_string(), u32::from(allocated.port()), origin.ip().to_string(), u32::from(origin.port()))) => result,
                            };
                            let channel = match opened {
                                Ok(Ok(channel)) => channel,
                                Err(_) => { let _ = handle.disconnect(Disconnect::ByApplication, "Forward timed out".into(), "en".into()).await; return; },
                                _ => return,
                            };
                            let mut channel = channel.into_stream();
                            tokio::select! { _ = cancel.cancelled() => {}, _ = tokio::io::copy_bidirectional(&mut phone, &mut channel) => {} }
                        });
                    }
                }
            }
            while tasks.join_next().await.is_some() {}
        });
        Ok(true)
    }
    async fn cancel_tcpip_forward(
        &mut self,
        address: &str,
        port: u32,
        _: &mut server::Session,
    ) -> Result<bool> {
        if !self.forward.as_ref().is_some_and(|forward| {
            forward.address.ip().to_string() == address && u32::from(forward.address.port()) == port
        }) {
            return Ok(false);
        }
        if let Some(forward) = self.forward.take() {
            forward.cancel.cancel();
        }
        if let Some(id) = &self.registered {
            self.state
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .online(self.owner, id, None);
        }
        Ok(true)
    }
}

#[derive(Deserialize)]
struct DiscoveryQuery {
    ids: Vec<String>,
}
async fn discover(
    State(state): State<Arc<RelayState>>,
    Json(query): Json<DiscoveryQuery>,
) -> Response {
    let result = state
        .registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .discover(&query.ids);
    match result {
        Ok(records) => ([("Cache-Control", "no-store")], Json(records)).into_response(),
        Err(_) => (
            StatusCode::BAD_REQUEST,
            "Provide up to 32 valid pairing IDs",
        )
            .into_response(),
    }
}
fn origin_allowed(headers: &HeaderMap) -> bool {
    !headers.contains_key("Origin")
}
async fn laptop(
    State(state): State<Arc<RelayState>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !origin_allowed(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(permit) = state.controls.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    ws.max_message_size(65536)
        .max_frame_size(65536)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let stream = websocket::server_stream(socket, state.cancel.clone());
            state.accept(stream).await;
        })
}
async fn phone(
    State(state): State<Arc<RelayState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !origin_allowed(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(permit) = state.phones.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let id = query.get("host").filter(|id| !id.is_empty());
    let target = if let Some(id) = id {
        let credential = headers
            .get("Authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or("");
        let Some(target) = state
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .route(id, credential)
        else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "Host unavailable or pairing expired",
            )
                .into_response();
        };
        target
    } else {
        SocketAddr::from(([127, 0, 0, 1], state.public.port()))
    };
    let mut connected =
        tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(target)).await;
    if !matches!(connected, Ok(Ok(_))) && id.is_none() {
        let fallback = state
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .single_route();
        if let Some(fallback) = fallback {
            connected =
                tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(fallback)).await;
        }
    }
    let Ok(Ok(mut socket)) = connected else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Laptop is offline").into_response();
    };
    ws.max_message_size(65536).max_frame_size(65536).on_upgrade(move |ws| async move {
        let _permit = permit;
        let mut stream = websocket::server_stream(ws, state.cancel.clone());
        tokio::select! { _ = state.cancel.cancelled() => {}, _ = tokio::io::copy_bidirectional(&mut socket, &mut stream) => {} }
    })
}
