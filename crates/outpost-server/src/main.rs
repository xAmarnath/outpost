use anyhow::{Context, Result, bail};
use outpost_server::{AppState, router};
use std::{env, net::SocketAddr, path::PathBuf, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let token = match env::var("WFY_TOKEN_FILE").ok().filter(|p| !p.is_empty()) {
        Some(path) => std::fs::read_to_string(path)
            .context("Cannot read WFY_TOKEN_FILE")?
            .trim()
            .to_owned(),
        None => env::var("WFY_TOKEN").unwrap_or_default(),
    };
    let address = env::var("WFY_LISTEN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1:8787".into());
    if env::args().nth(1).as_deref() == Some("healthcheck") {
        return healthcheck(&address, &token).await;
    }
    let root = env::var_os("WFY_ROOT")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if cfg!(windows) {
                PathBuf::from(env::var_os("USERPROFILE").unwrap_or_default())
                    .join("Outpost/workspaces")
            } else {
                PathBuf::from("/workspaces")
            }
        });
    let state = AppState::new(root, token.clone()).map_err(|e| e.0)?;
    let listener = tokio::net::TcpListener::bind(&address).await?;
    let host = outpost_transport::host::start_host_from_env(&token).await?;
    let relay = outpost_transport::client::start_relay_from_env(&token)?;
    let relay_state = state.clone();
    let relay_task = tokio::spawn(async move {
        if let Some(relay) = relay {
            let mut interval = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = relay_state.shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        *relay_state.relay_status.write().unwrap_or_else(|e| e.into_inner()) = relay.status();
                    }
                }
            }
            relay.shutdown().await;
        }
    });
    let stopped = state.shutdown.clone();
    let signal = tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! { result = tokio::signal::ctrl_c() => result?, _ = term.recv() => {} }
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await?;
        stopped.cancel();
        Ok::<_, std::io::Error>(())
    });
    tracing::info!(%address, "Outpost listening");
    let shutdown = state.shutdown.clone();
    let wait_shutdown = shutdown.clone();
    let cleanup = state.clone();
    let mut serving = tokio::spawn(async move {
        axum::serve(listener, router(state))
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
    });
    let result = tokio::select! {
        result = &mut serving => {
            cleanup.shutdown.cancel();
            result.context("HTTP server task failed")?.context("HTTP server failed")
        },
        _ = wait_shutdown.cancelled() => {
            match tokio::time::timeout(Duration::from_secs(10), &mut serving).await {
                Ok(result) => result.context("HTTP server task failed")?.context("HTTP server failed"),
                Err(_) => { serving.abort(); let _ = serving.await; Ok(()) }
            }
        },
    };
    signal.abort();
    cleanup.sessions.drain().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), cleanup.assistants.drain()).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), relay_task).await;
    if let Some(host) = host {
        let _ = tokio::time::timeout(Duration::from_secs(10), host.shutdown()).await;
    }
    result
}

async fn healthcheck(address: &str, token: &str) -> Result<()> {
    let mut address: SocketAddr = address.parse().context("Invalid WFY_LISTEN")?;
    if address.ip().is_unspecified() {
        address.set_ip(if address.is_ipv6() {
            std::net::Ipv6Addr::LOCALHOST.into()
        } else {
            std::net::Ipv4Addr::LOCALHOST.into()
        });
    }
    tokio::time::timeout(Duration::from_secs(4), async {
        let mut stream = tokio::net::TcpStream::connect(address).await?;
        stream.write_all(format!("GET /api/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
        let mut response = Vec::new();
        BufReader::new(stream).take(1024).read_until(b'\n', &mut response).await?;
        if !response.ends_with(b"\r\n") || !response.starts_with(b"HTTP/1.1 200 ") { bail!("Outpost health check failed"); }
        Ok(())
    }).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn check_response(chunks: Vec<Vec<u8>>) -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            for chunk in chunks {
                if socket.write_all(&chunk).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let result = healthcheck(&address.to_string(), "test").await;
        peer.await?;
        result
    }

    #[tokio::test]
    async fn healthcheck_accepts_fragmented_status() {
        check_response(vec![b"HTTP/1.1 2".to_vec(), b"00 OK\r\n".to_vec()])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn healthcheck_rejects_failed_truncated_and_oversized_status() {
        for response in [
            b"HTTP/1.1 401 Unauthorized\r\n".to_vec(),
            b"HTTP/1.1 200 ".to_vec(),
            [b"HTTP/1.1 200 ".as_slice(), &vec![b'x'; 2048], b"\r\n"].concat(),
        ] {
            assert!(check_response(vec![response]).await.is_err());
        }
    }
}
