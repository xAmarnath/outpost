use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use futures_util::{SinkExt, StreamExt};
use outpost_server::{AppState, router};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use tower::ServiceExt;

const TOKEN: &str = "terminal-tests-with-a-long-enough-token";
fn fixture() -> (tempfile::TempDir, Arc<AppState>, Router) {
    let tmp = tempfile::tempdir().unwrap();
    for project in ["one", "two"] {
        std::fs::create_dir_all(tmp.path().join(project).join(".git")).unwrap();
    }
    let state = AppState::new(tmp.path(), TOKEN.into()).unwrap();
    let app = router(state.clone());
    (tmp, state, app)
}
async fn request(app: &Router, method: &str, route: &str, body: Value) -> (u16, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(route)
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 2 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn sessions_validate_ownership_and_end_real_shells() {
    let (_tmp, state, app) = fixture();
    for body in [
        json!({"id":"../escape"}),
        json!({"kind":"unknown"}),
        json!({"kind":"task","command":" "}),
    ] {
        assert_eq!(request(&app, "POST", "/api/session", body).await.0, 400);
    }
    let id = format!("wfy-{}", outpost_core::fs::random_id());
    let body = json!({"id":id,"project":"one","title":"Owned shell","kind":"shell"});
    let created = request(&app, "POST", "/api/session", body.clone()).await;
    assert_eq!(created.0, 200, "{}", created.1);
    assert_eq!(request(&app, "POST", "/api/session", body).await.0, 200);
    assert_eq!(
        request(
            &app,
            "POST",
            "/api/session",
            json!({"id":id,"project":"two"})
        )
        .await
        .0,
        409
    );
    assert_eq!(
        request(
            &app,
            "POST",
            "/api/session/end",
            json!({"id":id,"project":"two"})
        )
        .await
        .0,
        409
    );
    let listed = request(&app, "GET", "/api/sessions", Value::Null).await;
    assert_eq!(listed.0, 200);
    assert!(
        listed
            .1
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == id && s["title"] == "Owned shell")
    );
    let (_other_tmp, other_state, other) = fixture();
    assert_eq!(
        request(&other, "GET", "/api/sessions", Value::Null).await.1,
        json!([])
    );
    assert_eq!(
        request(&other, "POST", "/api/session/end", json!({"id":id}))
            .await
            .0,
        200
    );
    assert_eq!(
        request(&app, "POST", "/api/session/end", json!({"id":id}))
            .await
            .0,
        200
    );
    assert_eq!(
        request(&app, "GET", "/api/sessions", Value::Null).await.1,
        json!([])
    );
    state.sessions.drain().await;
    other_state.sessions.drain().await;
    assert_eq!(
        request(&app, "POST", "/api/session", json!({"kind":"shell"}))
            .await
            .0,
        409
    );
}

#[cfg(not(windows))]
#[tokio::test]
async fn detached_tmux_session_survives_backend_restart() {
    let (tmp, state, app) = fixture();
    let id = format!("wfy-{}", outpost_core::fs::random_id());
    let created = request(
        &app,
        "POST",
        "/api/session",
        json!({"id":id,"project":"one"}),
    )
    .await;
    assert_eq!(created.0, 200, "{}", created.1);
    state.sessions.drain().await;
    drop(app);
    drop(state);
    let state = AppState::new(tmp.path(), TOKEN.into()).unwrap();
    let app = router(state.clone());
    let listed = request(&app, "GET", "/api/sessions", Value::Null).await;
    assert!(listed.1.as_array().unwrap().iter().any(|s| s["id"] == id));
    assert_eq!(
        request(
            &app,
            "POST",
            "/api/session",
            json!({"id":id,"project":"one"})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        request(&app, "POST", "/api/session/end", json!({"id":id}))
            .await
            .0,
        200
    );
    state.sessions.drain().await;
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
async fn connect(url: &str) -> Socket {
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    connect_async(req).await.unwrap().0
}
async fn expect_output(socket: &mut Socket, marker: &str) {
    let mut bytes = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match socket.next().await.expect("terminal closed").unwrap() {
                Message::Binary(chunk) => {
                    bytes.extend_from_slice(&chunk);
                    // PowerShell/PSReadLine asks the terminal for cursor position.
                    if chunk.windows(4).any(|w| w == b"\x1b[6n") {
                        socket
                            .send(Message::Binary(b"\x1b[1;1R".to_vec().into()))
                            .await
                            .unwrap();
                    }
                    if String::from_utf8_lossy(&bytes).contains(marker) {
                        break;
                    }
                    assert!(bytes.len() < 2 << 20, "terminal produced excessive output");
                }
                Message::Ping(bytes) => {
                    socket.send(Message::Pong(bytes)).await.unwrap();
                }
                Message::Close(_) => panic!("terminal closed before {marker}"),
                _ => {}
            }
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "terminal output timed out waiting for {marker}: {:?}",
        String::from_utf8_lossy(&bytes)
    );
}

#[tokio::test]
async fn websocket_binary_input_replay_resize_and_reconnect() {
    let (_tmp, state, app) = fixture();
    let id = format!("wfy-{}", outpost_core::fs::random_id());
    let command = if cfg!(windows) {
        "[Console]::WriteLine('OUTPOST_TERMINAL_READY'); $line = [Console]::ReadLine(); [Console]::WriteLine('OUTPOST_' + $line)"
    } else {
        "printf 'OUTPOST_TERMINAL_READY\\n'; read -r line; printf 'OUTPOST_%s\\n' \"$line\""
    };
    let created = request(
        &app,
        "POST",
        "/api/session",
        json!({"id":id,"kind":"task","command":command}),
    )
    .await;
    assert_eq!(created.0, 200, "{}", created.1);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/api/terminal/{id}", listener.local_addr().unwrap());
    let shutdown = state.shutdown.clone();
    let server_app = app.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, server_app)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .unwrap();
    });
    let mut socket = connect(&url).await;
    expect_output(&mut socket, "OUTPOST_TERMINAL_READY").await;
    socket
        .send(Message::Text(r#"{"cols":120,"rows":40}"#.into()))
        .await
        .unwrap();
    socket.close(None).await.unwrap();
    let mut socket = connect(&url).await;
    expect_output(&mut socket, "OUTPOST_TERMINAL_READY").await;
    let command = "ROUNDTRIP\r";
    socket
        .send(Message::Binary(command.as_bytes().to_vec().into()))
        .await
        .unwrap();
    expect_output(&mut socket, "OUTPOST_ROUNDTRIP").await;
    assert_eq!(
        request(&app, "POST", "/api/session/end", json!({"id":id}))
            .await
            .0,
        200
    );
    state.shutdown.cancel();
    state.sessions.drain().await;
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}
