use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::SinkExt;
use outpost_core::pairing::host_id;
use outpost_transport::{
    HostConfig, HostService, RelayClient, RelayClientConfig,
    identity::load_or_create,
    registry::{Registration, Registry},
    relay::{RelayConfig, RelayService},
    websocket,
};
use russh::{
    client,
    keys::{HashAlg, PrivateKey, PublicKeyOrCertificate},
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "test-token-with-at-least-thirty-two-characters";

#[tokio::test]
async fn relay_pinning_reconnect_and_identity_continuity() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir()?;
        let (first, key) = relay(dir.path()).await?;
        let control = first.control_address;
        let host = HostService::start(HostConfig {
            listen: loopback(),
            identity_dir: dir.path().join("host"),
            user: "outpost".into(),
            token: TOKEN.into(),
        })
        .await?;
        let registration = registration(&host.key, 5);
        let make_config = |fingerprint| RelayClientConfig {
            address: control.to_string(),
            websocket: None,
            token: TOKEN.into(),
            fingerprint,
            local: host.local_addr(),
            public_port: 2223,
            pairing: Some((registration.clone(), host.key.as_ref().clone())),
        };
        let wrong_key = load_or_create(&dir.path().join("wrong_key"))?;
        let rejected = RelayClient::start(make_config(
            wrong_key
                .public_key()
                .fingerprint(HashAlg::Sha256)
                .to_string(),
        ))?;
        assert!(connected(&rejected).await.is_err());
        assert_eq!(rejected.status()["state"], "retrying");
        rejected.shutdown().await;
        let client = RelayClient::start(make_config(
            key.public_key().fingerprint(HashAlg::Sha256).to_string(),
        ))?;
        connected(&client).await?;
        first.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while client.status()["state"] == "connected" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let second = RelayService::start(RelayConfig {
            control,
            public: loopback(),
            http: Some(loopback()),
            identity: dir.path().join("relay_key"),
            registry: dir.path().join("hosts.json"),
            token: TOKEN.into(),
        })
        .await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while client.status()["state"] != "connected" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let (status, records) =
            discover(second.http_address.unwrap(), &[registration.pair_id]).await?;
        assert_eq!(status, 200);
        assert_eq!(records[0]["hostId"], registration.host_id);
        assert_eq!(records[0]["online"], true);
        client.shutdown().await;
        host.shutdown().await;
        second.shutdown().await;
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

/// Build tests/compat first; OUTPOST_GO_PEER points to its executable.
#[tokio::test]
#[ignore = "requires independently built legacy Go peer; see tests/compat/README.md"]
async fn legacy_go_peer_compatibility() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = std::env::var("OUTPOST_GO_PEER")?;
        let dir = tempfile::tempdir()?;
        let host = HostService::start(HostConfig {
            listen: loopback(),
            identity_dir: dir.path().join("host"),
            user: "outpost".into(),
            token: TOKEN.into(),
        })
        .await?;
        let (relay, _) = relay(dir.path()).await?;
        let (echo_address, echo_task) = echo().await;
        for (mode, address, key, extra) in [
            (
                "host",
                host.local_addr(),
                dir.path().join("host/host_ed25519"),
                echo_address.port().to_string(),
            ),
            (
                "relay",
                relay.control_address,
                dir.path().join("relay_key"),
                dir.path()
                    .join("host/host_ed25519")
                    .to_string_lossy()
                    .into_owned(),
            ),
        ] {
            let output = tokio::process::Command::new(&peer)
                .arg(mode)
                .arg(address.to_string())
                .arg(key)
                .arg(TOKEN)
                .arg(extra)
                .kill_on_drop(true)
                .output()
                .await?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            println!("{}", String::from_utf8_lossy(&output.stdout));
        }
        relay.shutdown().await;
        host.shutdown().await;
        echo_task.abort();
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn cancellation_closes_a_stalled_ssh_handshake() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let key = load_or_create(&dir.path().join("key"))?;
    let listener = TcpListener::bind(loopback()).await?;
    let client = RelayClient::start(RelayClientConfig {
        address: listener.local_addr()?.to_string(),
        websocket: None,
        token: TOKEN.into(),
        fingerprint: key.public_key().fingerprint(HashAlg::Sha256).to_string(),
        local: "127.0.0.1:2222".parse()?,
        public_port: 2223,
        pairing: None,
    })?;
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await??;
    tokio::time::timeout(Duration::from_secs(3), client.shutdown()).await?;
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), socket.read_to_end(&mut bytes)).await??;
    Ok(())
}
fn loopback() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}
struct PinKey(String);
impl client::Handler for PinKey {
    type Error = anyhow::Error;
    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        Ok(key.certificate().is_none()
            && key.public_key().fingerprint(HashAlg::Sha256).to_string() == self.0)
    }
}
async fn ssh(address: SocketAddr, key: &PrivateKey) -> Result<client::Handle<PinKey>> {
    client::connect(
        Arc::new(client::Config::default()),
        address,
        PinKey(key.public_key().fingerprint(HashAlg::Sha256).to_string()),
    )
    .await
}
fn registration(key: &PrivateKey, number: u8) -> Registration {
    let public = key.public_key().to_bytes().unwrap();
    Registration {
        host_id: host_id(&public),
        pair_id: format!("{number:064x}"),
        sealed: STANDARD.encode([number; 40]),
        public_key: STANDARD.encode(public),
        signature: String::new(),
    }
}
async fn echo() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(loopback()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = socket.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    (address, task)
}
async fn assert_echo(
    handle: &client::Handle<PinKey>,
    address: SocketAddr,
    message: &[u8],
) -> Result<()> {
    let mut channel = handle
        .channel_open_direct_tcpip("localhost", u32::from(address.port()), "127.0.0.1", 12345)
        .await?
        .into_stream();
    channel.write_all(message).await?;
    channel.flush().await?;
    let mut result = vec![0; message.len()];
    tokio::time::timeout(Duration::from_secs(5), channel.read_exact(&mut result)).await??;
    assert_eq!(result, message);
    channel.shutdown().await?;
    Ok(())
}

#[test]
fn identity_and_registry_survive_reload_and_reject_replay() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let key_path = dir.path().join("key");
    let key = load_or_create(&key_path)?;
    assert_eq!(key.public_key(), load_or_create(&key_path)?.public_key());
    let original = std::fs::read(&key_path)?;
    std::fs::write(&key_path, b"corrupt")?;
    assert!(load_or_create(&key_path).is_err());
    assert_eq!(std::fs::read(&key_path)?, b"corrupt");
    std::fs::write(&key_path, original)?;
    let mut request = registration(&key, 1);
    request.sign(&key, b"first session")?;
    request.verify(b"first session")?;
    assert!(request.verify(b"second session").is_err());
    let mut tampered = request.clone();
    tampered.sealed = STANDARD.encode([42; 40]);
    assert!(tampered.verify(b"first session").is_err());
    let path = dir.path().join("hosts.json");
    let mut registry = Registry::load(&path)?;
    registry.register(1, &request, b"first session")?;
    assert!(registry.register(2, &request, b"first session").is_err());
    let destination = "127.0.0.1:2222".parse()?;
    registry.online(1, &request.host_id, Some(destination));
    assert_eq!(
        registry.route(&request.host_id, &request.pair_id),
        Some(destination)
    );
    assert!(registry.route(&request.host_id, "incorrect").is_none());
    registry.offline(2, &request.host_id)?;
    assert!(registry.discover(&[request.pair_id.clone()])?[0].online);
    registry.offline(1, &request.host_id)?;
    let loaded = Registry::load(path)?;
    let records = loaded.discover(&[request.pair_id])?;
    assert_eq!(records.len(), 1);
    assert!(!records[0].online);
    assert!(records[0].record.last_seen > 0);
    assert!(loaded.discover(&[]).is_err());
    assert!(loaded.discover(&["bad".into()]).is_err());
    Ok(())
}

#[tokio::test]
async fn host_authentication_forwarding_and_shutdown() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir()?;
        let host = HostService::start(HostConfig {
            listen: loopback(),
            identity_dir: dir.path().into(),
            user: "outpost".into(),
            token: TOKEN.into(),
        })
        .await?;
        let key = host.key.clone();
        let (echo_address, echo_task) = echo().await;
        let mut rejected = ssh(host.local_addr(), &key).await?;
        assert!(
            !rejected
                .authenticate_password("outpost", "incorrect")
                .await?
                .success()
        );
        let mut accepted = ssh(host.local_addr(), &key).await?;
        assert!(
            accepted
                .authenticate_password("outpost", TOKEN)
                .await?
                .success()
        );
        assert_echo(&accepted, echo_address, b"encrypted forwarding round trip").await?;
        assert!(
            accepted
                .channel_open_direct_tcpip("192.0.2.1", 80, "127.0.0.1", 1)
                .await
                .is_err()
        );
        assert!(
            accepted
                .channel_open_direct_tcpip("localhost", 0, "127.0.0.1", 1)
                .await
                .is_err()
        );
        let client_key = load_or_create(&dir.path().join("authorized_client"))?;
        std::fs::write(
            dir.path().join("authorized_keys"),
            format!("# comment\n{}\n", client_key.public_key().to_openssh()?),
        )?;
        let mut public_key = ssh(host.local_addr(), &key).await?;
        assert!(
            public_key
                .authenticate_publickey(
                    "outpost",
                    russh::keys::key::PrivateKeyWithHashAlg::new(Arc::new(client_key), None)
                )
                .await?
                .success()
        );
        assert_echo(&public_key, echo_address, b"authorized key works").await?;
        let address = host.local_addr();
        tokio::time::timeout(Duration::from_secs(5), host.shutdown()).await?;
        assert!(TcpStream::connect(address).await.is_err());
        let _ = tokio::time::timeout(Duration::from_secs(5), accepted).await?;
        echo_task.abort();
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

async fn relay(dir: &std::path::Path) -> Result<(RelayService, PrivateKey)> {
    let key = load_or_create(&dir.join("relay_key"))?;
    let service = RelayService::start(RelayConfig {
        control: loopback(),
        public: loopback(),
        http: Some(loopback()),
        identity: dir.join("relay_key"),
        registry: dir.join("hosts.json"),
        token: TOKEN.into(),
    })
    .await?;
    Ok((service, key))
}
async fn connected(client: &RelayClient) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while client.status()["state"] != "connected" {
            if client.status()["state"] == "retrying" {
                anyhow::bail!("{}", client.status());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await?
}
async fn discover(address: SocketAddr, ids: &[String]) -> Result<(u16, serde_json::Value)> {
    let body = serde_json::json!({"ids": ids}).to_string();
    let mut socket = TcpStream::connect(address).await?;
    socket.write_all(format!("POST /discover HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await?;
    let mut raw = String::new();
    socket.read_to_string(&mut raw).await?;
    let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = headers.split_whitespace().nth(1).unwrap().parse()?;
    Ok((
        status,
        serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
    ))
}

#[tokio::test]
async fn two_hosts_discover_and_nested_ssh_over_websocket() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(40), async {
        let dir = tempfile::tempdir()?;
        let (relay, relay_key) = relay(dir.path()).await?;
        let http = relay.http_address.unwrap();
        let (echo_address, echo_task) = echo().await;
        let mut hosts = Vec::new();
        let mut clients = Vec::new();
        let mut registrations = Vec::new();
        for index in 1..=2 {
            let host = HostService::start(HostConfig {
                listen: loopback(),
                identity_dir: dir.path().join(format!("host{index}")),
                user: "outpost".into(),
                token: TOKEN.into(),
            })
            .await?;
            let registration = registration(&host.key, index);
            let client = RelayClient::start(RelayClientConfig {
                address: relay.control_address.to_string(),
                websocket: (index == 2).then(|| format!("ws://{http}/laptop")),
                token: TOKEN.into(),
                fingerprint: relay_key
                    .public_key()
                    .fingerprint(HashAlg::Sha256)
                    .to_string(),
                local: host.local_addr(),
                public_port: 2223,
                pairing: Some((registration.clone(), host.key.as_ref().clone())),
            })?;
            connected(&client).await?;
            registrations.push(registration);
            hosts.push(host);
            clients.push(client);
        }
        let ids = registrations
            .iter()
            .map(|r| r.pair_id.clone())
            .collect::<Vec<_>>();
        let (status, records) = discover(http, &ids).await?;
        assert_eq!(status, 200);
        assert_eq!(records.as_array().unwrap().len(), 2);
        assert!(
            records
                .as_array()
                .unwrap()
                .iter()
                .all(|record| record["online"] == true)
        );
        for (index, registration) in registrations.iter().enumerate() {
            let url = format!("ws://{http}/phone?host={}", registration.host_id);
            assert!(tokio_tungstenite::connect_async(&url).await.is_err());
            let mut request = url.into_client_request()?;
            request.headers_mut().insert(
                "Authorization",
                format!("Bearer {}", registration.pair_id).parse()?,
            );
            let (socket, _) = tokio_tungstenite::connect_async(request).await?;
            let cancel = CancellationToken::new();
            let stream = websocket::client_stream(socket, cancel.clone());
            let mut phone = client::connect_stream(
                Arc::new(client::Config::default()),
                stream,
                PinKey(
                    hosts[index]
                        .key
                        .public_key()
                        .fingerprint(HashAlg::Sha256)
                        .to_string(),
                ),
            )
            .await?;
            assert!(
                phone
                    .authenticate_password("outpost", TOKEN)
                    .await?
                    .success()
            );
            assert_echo(
                &phone,
                echo_address,
                format!("phone reaches host {index}").as_bytes(),
            )
            .await?;
            cancel.cancel();
        }
        for client in clients {
            client.shutdown().await;
        }
        // Session teardown must remove online routes, including WebSocket tunnels.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (_, records) = discover(http, &ids).await?;
                if records
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|r| r["online"] == false)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        for host in hosts {
            host.shutdown().await;
        }
        relay.shutdown().await;
        echo_task.abort();
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn relay_rejects_tampered_and_cross_session_registration() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(20), async {
        let dir = tempfile::tempdir()?;
        let (relay, key) = relay(dir.path()).await?;
        let host_key = load_or_create(&dir.path().join("host_key"))?;
        let mut first = ssh(relay.control_address, &key).await?;
        assert!(
            first
                .authenticate_password("laptop", TOKEN)
                .await?
                .success()
        );
        let mut registration = registration(&host_key, 3);
        registration.sign(
            &host_key,
            first.agent_session_binding().unwrap().session_id(),
        )?;
        let mut tampered = registration.clone();
        tampered.pair_id = format!("{:064x}", 4);
        assert!(
            first
                .send_global_request("outpost-register@v1", &serde_json::to_vec(&tampered)?, true)
                .await
                .is_err()
        );
        first
            .send_global_request(
                "outpost-register@v1",
                &serde_json::to_vec(&registration)?,
                true,
            )
            .await?;
        let mut second = ssh(relay.control_address, &key).await?;
        assert!(
            second
                .authenticate_password("laptop", TOKEN)
                .await?
                .success()
        );
        assert!(
            second
                .send_global_request(
                    "outpost-register@v1",
                    &serde_json::to_vec(&registration)?,
                    true
                )
                .await
                .is_err()
        );
        relay.shutdown().await;
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn websocket_binary_stream_empty_frames_and_rejections() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        for invalid in [
            Message::Text("unexpected".into()),
            Message::Binary(vec![1; 65537].into()),
        ] {
            let (left, right) = tokio::io::duplex(131072);
            let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                left,
                tokio_tungstenite::tungstenite::protocol::Role::Client,
                None,
            )
            .await;
            let mut peer = tokio_tungstenite::WebSocketStream::from_raw_socket(
                right,
                tokio_tungstenite::tungstenite::protocol::Role::Server,
                None,
            )
            .await;
            let cancel = CancellationToken::new();
            let mut stream = websocket::client_stream(ws, cancel.clone());
            peer.send(Message::Binary(Vec::new().into())).await?;
            peer.send(Message::Binary(b"first".to_vec().into())).await?;
            peer.send(Message::Binary(b"second".to_vec().into()))
                .await?;
            let mut message = [0u8; 11];
            stream.read_exact(&mut message).await?;
            assert_eq!(&message, b"firstsecond");
            peer.send(invalid).await?;
            assert_eq!(stream.read(&mut message).await?, 0);
        }
        assert!(websocket::validate_url("ws://example.com/laptop").is_err());
        assert!(websocket::validate_url("wss://user:secret@example.com/laptop").is_err());
        assert!(websocket::validate_url("wss://example.com/laptop").is_ok());
        Ok::<_, anyhow::Error>(())
    })
    .await?
}
