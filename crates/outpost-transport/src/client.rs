//! Laptop-initiated reverse SSH tunnel with persistent identity and bounded reconnects.
use crate::{
    identity::{require_token, token_matches},
    registry::Registration,
    websocket,
};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use outpost_core::pairing::{PairingProfile, derive_pairing_keys, encrypt_profile, host_id};
use russh::{
    Channel, Disconnect, client,
    keys::{HashAlg, PrivateKey, PublicKeyOrCertificate},
};
use std::{
    env,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpStream, sync::Semaphore, task::JoinHandle};
use tokio_util::sync::CancellationToken;

pub struct RelayClientConfig {
    pub address: String,
    pub websocket: Option<String>,
    pub token: String,
    pub fingerprint: String,
    pub local: SocketAddr,
    pub public_port: u16,
    pub pairing: Option<(Registration, PrivateKey)>,
}

pub struct RelayClient {
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
    status: Arc<Mutex<serde_json::Value>>,
}
impl Drop for RelayClient {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
impl RelayClient {
    pub fn start(config: RelayClientConfig) -> Result<Self> {
        require_token(&config.token)?;
        let fingerprint = config
            .fingerprint
            .strip_prefix("SHA256:")
            .context("Relay fingerprint must use SHA256")?;
        if base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(fingerprint)?
            .len()
            != 32
        {
            bail!("Invalid relay fingerprint");
        }
        if !config.local.ip().is_loopback() || config.local.port() == 0 || config.public_port == 0 {
            bail!("Invalid relay forwarding address");
        }
        if let Some(url) = &config.websocket {
            websocket::validate_url(url)?;
        }
        let cancel = CancellationToken::new();
        let status = Arc::new(Mutex::new(
            serde_json::json!({"state":"connecting", "error":""}),
        ));
        if let Some((registration, _)) = &config.pairing {
            let mut state = status.lock().unwrap_or_else(|e| e.into_inner());
            state["hostId"] = registration.host_id.clone().into();
            state["discovery"] = "enabled".into();
        }
        let stopped = cancel.clone();
        let state = status.clone();
        let task = tokio::spawn(async move {
            let mut backoff = 1u64;
            while !stopped.is_cancelled() {
                update(&state, "connecting", "");
                let started = tokio::time::Instant::now();
                let connection = stopped.child_token();
                let result = tokio::select! {
                    _ = stopped.cancelled() => Ok(()),
                    result = run(&config, &state, connection.clone()) => result,
                };
                connection.cancel();
                if stopped.is_cancelled() {
                    break;
                }
                update(
                    &state,
                    "retrying",
                    &result
                        .err()
                        .map(|error| error.to_string())
                        .unwrap_or_else(|| "Relay disconnected".into()),
                );
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = 1;
                }
                let delay = Duration::from_millis(
                    (backoff * 1000 + rand::random_range(0..=250)).min(20_000),
                );
                tokio::select! { _ = stopped.cancelled() => break, _ = tokio::time::sleep(delay) => {} }
                backoff = (backoff * 2).min(20);
            }
            update(&state, "stopped", "");
        });
        Ok(Self {
            cancel,
            task: Some(task),
            status,
        })
    }
    pub fn status(&self) -> serde_json::Value {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}
fn update(status: &Mutex<serde_json::Value>, state: &str, error: &str) {
    let mut status = status.lock().unwrap_or_else(|e| e.into_inner());
    status["state"] = state.into();
    status["error"] = error.into();
}

pub fn start_relay_from_env(api_token: &str) -> Result<Option<RelayClient>> {
    let Some(address) = env::var("WFY_RELAY_ADDRESS").ok().filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let parsed = url::Url::parse(&format!("ssh://{address}"))?;
    if parsed.host_str().is_none()
        || parsed.port().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !parsed.path().is_empty()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("WFY_RELAY_ADDRESS needs host:port");
    }
    let ssh: SocketAddr = env::var("WFY_SSH_LISTEN")
        .context("Embedded SSH is required for the relay")?
        .parse()?;
    let pairing = match env::var("WFY_PAIRING_PHRASE")
        .ok()
        .filter(|v| !v.is_empty())
    {
        None => None,
        Some(phrase) => {
            let key = PrivateKey::read_openssh_file(
                PathBuf::from(env::var("WFY_SSH_DIR")?).join("host_ed25519"),
            )?;
            let public = key.public_key().to_bytes()?;
            let keys = derive_pairing_keys(&phrase)?;
            let backend: SocketAddr = env::var("WFY_LISTEN")
                .context("Pairing requires WFY_LISTEN host:port")?
                .parse()?;
            let name = env::var("WFY_HOST_NAME")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| {
                    env::var("COMPUTERNAME")
                        .or_else(|_| env::var("HOSTNAME"))
                        .unwrap_or("Outpost laptop".into())
                })
                .trim()
                .chars()
                .take(60)
                .collect();
            let profile = PairingProfile {
                host_id: host_id(&public),
                name,
                user: env::var("WFY_SSH_USER")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .unwrap_or("outpost".into()),
                backend_port: backend.port().to_string(),
                token: api_token.into(),
                public_key: STANDARD.encode(public),
            };
            let sealed = encrypt_profile(&profile, &keys.pair_id, &keys.profile_key)?;
            Some((
                Registration {
                    host_id: profile.host_id,
                    pair_id: keys.pair_id.clone(),
                    sealed,
                    public_key: profile.public_key,
                    signature: String::new(),
                },
                key,
            ))
        }
    };
    Ok(Some(RelayClient::start(RelayClientConfig {
        address,
        websocket: env::var("WFY_RELAY_URL").ok().filter(|v| !v.is_empty()),
        token: env::var("WFY_RELAY_TOKEN")?,
        fingerprint: env::var("WFY_RELAY_FINGERPRINT")?,
        local: SocketAddr::from(([127, 0, 0, 1], ssh.port())),
        public_port: env::var("WFY_RELAY_PUBLIC_PORT")?.parse()?,
        pairing,
    })?))
}

trait Socket: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Socket for T {}
async fn run(
    config: &RelayClientConfig,
    status: &Mutex<serde_json::Value>,
    cancel: CancellationToken,
) -> Result<()> {
    let _guard = cancel.clone().drop_guard();
    let handler = RelayHandler {
        fingerprint: config.fingerprint.clone(),
        local: config.local,
        cancel: cancel.clone(),
        slots: Arc::new(Semaphore::new(32)),
    };
    let mut handle = tokio::time::timeout(Duration::from_secs(10), async {
        let socket: Box<dyn Socket> = if let Some(url) = &config.websocket {
            Box::new(websocket::dial(url, cancel.clone()).await?)
        } else {
            Box::new(TcpStream::connect(&config.address).await?)
        };
        let client = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        });
        client::connect_stream(
            client,
            crate::cancel_stream::CancelStream::new(socket, cancel.clone()),
            handler,
        )
        .await
    })
    .await??;
    // Always close the underlying session when setup fails or the caller cancels.
    let setup = tokio::time::timeout(Duration::from_secs(15), async {
        if !handle
            .authenticate_password("laptop", &config.token)
            .await?
            .success()
        {
            bail!("Relay authentication rejected");
        }
        if let Some((registration, key)) = &config.pairing {
            let mut registration = registration.clone();
            let id = handle
                .agent_session_binding()
                .context("Missing SSH session binding")?
                .session_id()
                .to_vec();
            if id.is_empty() {
                bail!("Missing SSH session identity");
            }
            registration.sign(key, &id)?;
            handle
                .send_global_request(
                    "outpost-register@v1",
                    &serde_json::to_vec(&registration)?,
                    true,
                )
                .await?;
            handle.tcpip_forward("127.0.0.1", 0).await?;
        } else {
            handle
                .tcpip_forward("0.0.0.0", u32::from(config.public_port))
                .await?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await;
    let outcome = match setup {
        Ok(Ok(())) => {
            update(status, "connected", "");
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(20),
                Duration::from_secs(20),
            );
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break Ok(()),
                    result = &mut handle => break result,
                    _ = interval.tick() => {
                        match tokio::time::timeout(Duration::from_secs(15), handle.send_global_request("keepalive@openssh.com", &[], true)).await {
                            Ok(Ok(_)) => {},
                            Ok(Err(error)) => break Err(error.into()),
                            Err(error) => break Err(error.into()),
                        }
                    }
                }
            }
        }
        Ok(Err(error)) => Err(error),
        Err(error) => Err(error.into()),
    };
    cancel.cancel();
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        handle.disconnect(Disconnect::ByApplication, "Closing relay", "en"),
    )
    .await;
    outcome
}

struct RelayHandler {
    fingerprint: String,
    local: SocketAddr,
    cancel: CancellationToken,
    slots: Arc<Semaphore>,
}
impl Drop for RelayHandler {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
impl client::Handler for RelayHandler {
    type Error = anyhow::Error;
    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        Ok(key.certificate().is_none()
            && token_matches(
                &self.fingerprint,
                &key.public_key().fingerprint(HashAlg::Sha256).to_string(),
            ))
    }
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        _: &str,
        _: u32,
        _: &str,
        _: u32,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<()> {
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            return Ok(());
        };
        let local = self.local;
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let connected = tokio::select! { _ = cancel.cancelled() => return, result = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(local)) => result };
            let Ok(Ok(mut socket)) = connected else {
                return;
            };
            reply.accept().await;
            let mut channel = channel.into_stream();
            tokio::select! { _ = cancel.cancelled() => {}, _ = tokio::io::copy_bidirectional(&mut socket, &mut channel) => {} }
        });
        Ok(())
    }
}
