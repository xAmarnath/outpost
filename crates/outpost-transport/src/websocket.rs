use anyhow::{Result, bail};
use futures_util::{SinkExt, StreamExt};
use std::{net::IpAddr, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;

pub fn validate_url(raw: &str) -> Result<()> {
    let url = url::Url::parse(raw)?;
    let loopback = url
        .host_str()
        .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback());
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || (url.scheme() != "wss" && !(url.scheme() == "ws" && loopback))
    {
        bail!("Relay WebSocket URL must use wss:// (ws:// is allowed only on loopback)");
    }
    Ok(())
}

pub async fn dial(raw: &str, cancel: CancellationToken) -> Result<DuplexStream> {
    validate_url(raw)?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(65536))
        .max_frame_size(Some(65536));
    let (socket, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async_with_config(raw, Some(config), true),
    )
    .await??;
    Ok(client_stream(socket, cancel))
}

pub fn client_stream<S>(socket: WebSocketStream<S>, cancel: CancellationToken) -> DuplexStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (stream, bridge) = tokio::io::duplex(65536);
    tokio::spawn(async move {
        let (mut sink, mut source) = socket.split();
        let (mut read, mut write) = tokio::io::split(bridge);
        let inbound = async {
            while let Some(frame) = source.next().await {
                match frame? {
                    Message::Binary(bytes) if bytes.len() <= 65536 => {
                        write.write_all(&bytes).await?
                    }
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Close(_) => break,
                    _ => bail!("Binary WebSocket messages required"),
                }
            }
            Ok::<(), anyhow::Error>(())
        };
        let outbound = async {
            let mut buffer = vec![0u8; 32768];
            loop {
                let length = read.read(&mut buffer).await?;
                if length == 0 {
                    break;
                }
                tokio::time::timeout(
                    Duration::from_secs(15),
                    sink.send(Message::Binary(buffer[..length].to_vec().into())),
                )
                .await??;
            }
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! { _ = inbound => {}, _ = outbound => {}, _ = cancel.cancelled() => {} }
    });
    stream
}

pub fn server_stream(
    socket: axum::extract::ws::WebSocket,
    cancel: CancellationToken,
) -> DuplexStream {
    use axum::extract::ws::Message;
    let (stream, bridge) = tokio::io::duplex(65536);
    tokio::spawn(async move {
        let (mut sink, mut source) = socket.split();
        let (mut read, mut write) = tokio::io::split(bridge);
        let inbound = async {
            while let Some(frame) = source.next().await {
                match frame? {
                    Message::Binary(bytes) if bytes.len() <= 65536 => {
                        write.write_all(&bytes).await?
                    }
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Close(_) => break,
                    _ => bail!("Binary WebSocket messages required"),
                }
            }
            Ok::<(), anyhow::Error>(())
        };
        let outbound = async {
            let mut buffer = vec![0u8; 32768];
            loop {
                let length = read.read(&mut buffer).await?;
                if length == 0 {
                    break;
                }
                tokio::time::timeout(
                    Duration::from_secs(15),
                    sink.send(Message::Binary(buffer[..length].to_vec().into())),
                )
                .await??;
            }
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! { _ = inbound => {}, _ = outbound => {}, _ = cancel.cancelled() => {} }
    });
    stream
}
