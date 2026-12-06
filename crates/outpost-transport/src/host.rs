use crate::identity::{authorized_key, load_or_create, require_token, token_matches};
use anyhow::{Context, Result, bail};
use russh::{
    Channel, Disconnect,
    keys::PrivateKey,
    server::{self, Auth, ChannelOpenHandle},
};
use std::{
    env, fs,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct HostConfig {
    pub listen: SocketAddr,
    pub identity_dir: PathBuf,
    pub user: String,
    pub token: String,
}

pub struct HostService {
    address: SocketAddr,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
    pub key: Arc<PrivateKey>,
}
impl Drop for HostService {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl HostService {
    pub async fn start(config: HostConfig) -> Result<Self> {
        require_token(&config.token)?;
        if config.user.is_empty() || config.user.len() > 128 {
            bail!("Invalid Outpost SSH user");
        }
        let key = Arc::new(load_or_create(&config.identity_dir.join("host_ed25519"))?);
        fs::write(
            config.identity_dir.join("host_ed25519.pub"),
            format!("{}\n", key.public_key().to_openssh()?),
        )?;
        let listener = TcpListener::bind(config.listen).await?;
        let address = listener.local_addr()?;
        let cancel = CancellationToken::new();
        let stopped = cancel.clone();
        let ssh = ssh_config(
            key.as_ref().clone(),
            "SSH-2.0-Outpost_0.5.0",
            Duration::from_secs(180),
        );
        let config = Arc::new(config);
        let task = tokio::spawn(async move {
            let slots = Arc::new(Semaphore::new(32));
            let mut tasks = JoinSet::new();
            loop {
                tokio::select! {
                    _ = stopped.cancelled() => break,
                    Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                    incoming = listener.accept() => {
                        let Ok((stream, _)) = incoming else { break; };
                        let Ok(permit) = slots.clone().try_acquire_owned() else { continue; };
                        let handler = HostConnection { config: config.clone(), authenticated: Arc::new(AtomicBool::new(false)), cancel: stopped.child_token(), forwards: Arc::new(Semaphore::new(32)) };
                        let auth = handler.authenticated.clone();
                        let connection_cancel = handler.cancel.clone();
                        let ssh = ssh.clone();
                        tasks.spawn(async move { let _permit = permit; let _ = serve_connection(stream, ssh, handler, auth, connection_cancel).await; });
                    }
                }
            }
            stopped.cancel();
            while tasks.join_next().await.is_some() {}
        });
        Ok(Self {
            address,
            cancel,
            task: Some(task),
            key,
        })
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }
    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

pub async fn start_host_from_env(token: &str) -> Result<Option<HostService>> {
    let Some(listen) = env::var("WFY_SSH_LISTEN").ok().filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let dir = env::var("WFY_SSH_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .context("WFY_SSH_DIR is required for a persistent SSH identity")?;
    Ok(Some(
        HostService::start(HostConfig {
            listen: listen.parse()?,
            identity_dir: dir.into(),
            user: env::var("WFY_SSH_USER")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or("outpost".into()),
            token: token.into(),
        })
        .await?,
    ))
}

pub(crate) fn ssh_config(key: PrivateKey, name: &str, idle: Duration) -> Arc<server::Config> {
    Arc::new(server::Config {
        keys: vec![key],
        server_id: russh::SshId::Standard(name.to_string().into()),
        max_auth_attempts: 3,
        inactivity_timeout: Some(idle),
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        ..Default::default()
    })
}

pub(crate) async fn serve_connection<S, H>(
    stream: S,
    config: Arc<server::Config>,
    handler: H,
    auth: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    H: server::Handler<Error = anyhow::Error> + Send + 'static,
{
    let _guard = cancel.clone().drop_guard();
    let stream = crate::cancel_stream::CancelStream::new(stream, cancel.clone());
    let session = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        result = tokio::time::timeout(Duration::from_secs(10), server::run_stream(config, stream, handler)) => result??,
    };
    let handle = session.handle();
    tokio::pin!(session);
    tokio::select! {
        result = &mut session => return result,
        _ = cancel.cancelled() => {},
        _ = tokio::time::sleep(Duration::from_secs(10)) => {
            if auth.load(Ordering::Acquire) {
                tokio::select! { result = &mut session => return result, _ = cancel.cancelled() => {} }
            }
        }
    }
    let _ = handle
        .disconnect(
            Disconnect::ByApplication,
            "Closing connection".into(),
            "en".into(),
        )
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(3), &mut session).await;
    cancel.cancel();
    Ok(())
}

pub fn loopback_destination(host: &str, port: u32) -> Result<SocketAddr> {
    let port = u16::try_from(port)
        .ok()
        .filter(|p| *p != 0)
        .context("Invalid destination port")?;
    let ip: IpAddr = if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1".parse()?
    } else {
        host.parse()
            .context("Outpost forwards to laptop localhost only")?
    };
    if !ip.is_loopback() {
        bail!("Outpost forwards to laptop localhost only");
    }
    Ok(SocketAddr::new(ip, port))
}

struct HostConnection {
    config: Arc<HostConfig>,
    authenticated: Arc<AtomicBool>,
    cancel: CancellationToken,
    forwards: Arc<Semaphore>,
}
impl Drop for HostConnection {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl server::Handler for HostConnection {
    type Error = anyhow::Error;
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth> {
        Ok(
            if user == self.config.user && token_matches(&self.config.token, password) {
                Auth::Accept
            } else {
                Auth::reject()
            },
        )
    }
    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth> {
        Ok(
            if user == self.config.user
                && authorized_key(
                    &self.config.identity_dir.join("authorized_keys"),
                    key.public_key,
                )
            {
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
        _: &[u8],
        _: &mut server::Session,
    ) -> Result<bool> {
        Ok(matches!(
            name,
            "keepalive@openssh.com" | "no-more-sessions@openssh.com"
        ))
    }
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<server::Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<()> {
        let Ok(address) = loopback_destination(host, port) else {
            return Ok(());
        };
        let Ok(permit) = self.forwards.clone().try_acquire_owned() else {
            return Ok(());
        };
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let connected = tokio::select! { _ = cancel.cancelled() => return, result = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(address)) => result };
            let Ok(Ok(mut socket)) = connected else {
                return;
            };
            reply.accept().await;
            let mut stream = channel.into_stream();
            tokio::select! { _ = cancel.cancelled() => {}, _ = tokio::io::copy_bidirectional(&mut stream, &mut socket) => {} }
        });
        Ok(())
    }
}
