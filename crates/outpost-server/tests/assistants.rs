use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use outpost_server::{AppState, router};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;
const TOKEN: &str = "test-token-with-at-least-thirty-two-characters";
async fn request(app: &Router, method: &str, uri: &str, body: Value) -> (u16, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 8 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"raw":String::from_utf8_lossy(&bytes)})),
    )
}
fn fixture(provider: &str) -> (tempfile::TempDir, Arc<AppState>, Router) {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("demo/.git")).unwrap();
    let path = temp
        .path()
        .join(if cfg!(windows) { "fake.ps1" } else { "fake.sh" });
    let events = if provider == "codex" {
        vec![
            json!({"type":"thread.started","thread_id":"saved-thread"}),
            json!({"type":"item.updated","item":{"type":"agent_message","id":"answer","text":"partial"}}),
            json!({"type":"item.completed","item":{"type":"agent_message","id":"answer","text":"complete reply"}}),
        ]
    } else {
        vec![
            json!({"type":"system","subtype":"init","session_id":"saved-thread"}),
            json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"answer"}}}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"text":"partial"}}}),
            json!({"type":"assistant","message":{"id":"answer","content":[{"type":"text","text":"complete reply"}]}}),
        ]
    };
    let script = if cfg!(windows) {
        let lines = events
            .iter()
            .map(|e| format!("Write-Output '{}'", e.to_string().replace('\'', "''")))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "$prompt = [Console]::In.ReadToEnd()\nAdd-Content -LiteralPath '{}' -Value ($args -join ' ')\n{lines}\nif ($prompt -eq 'wait') {{ Start-Sleep -Seconds 120 }}\nexit 0\n",
            temp.path()
                .join("calls.txt")
                .to_string_lossy()
                .replace('\'', "''")
        )
    } else {
        let lines = events
            .iter()
            .map(|e| format!("printf '%s\\n' '{}'", e.to_string().replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "#!/bin/sh\nprompt=$(cat)\nprintf '%s\\n' \"$*\" >> '{}'\n{lines}\nif [ \"$prompt\" = wait ]; then sleep 120; fi\n",
            temp.path()
                .join("calls.txt")
                .to_string_lossy()
                .replace('\'', "'\\''")
        )
    };
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let state = AppState::new(temp.path(), TOKEN.into()).unwrap();
    let mut settings = state.config();
    settings.env.insert(
        format!("OUTPOST_{}_PATH", provider.to_uppercase()),
        path.to_string_lossy().into_owned(),
    );
    state.save_settings(settings).unwrap();
    let app = router(state.clone());
    (temp, state, app)
}
async fn finished(app: &Router, uri: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (status, c) = request(app, "GET", uri, Value::Null).await;
            assert_eq!(status, 200, "{c}");
            if c["running"] == false {
                return c;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("reply finished")
}
#[tokio::test]
async fn fake_clis_stream_resume_deduplicate_cancel_and_persist() {
    for provider in ["codex", "claude"] {
        let (temp, state, app) = fixture(provider);
        let (status, c) = request(
            &app,
            "POST",
            "/api/ai/chats",
            json!({"project":"demo","provider":provider}),
        )
        .await;
        assert_eq!(status, 200, "{c}");
        let uri = format!("/api/ai/chats/{}", c["id"].as_str().unwrap());
        let send = format!("{uri}/message");
        let prompt = json!({"message":"hello","requestId":"first"});
        let (a, b) = tokio::join!(
            request(&app, "POST", &send, prompt.clone()),
            request(&app, "POST", &send, prompt.clone())
        );
        assert_eq!((a.0, b.0), (200, 200));
        let chat = finished(&app, &uri).await;
        assert_eq!(chat["threadId"], "saved-thread");
        assert!(chat.get("error").is_none(), "{chat}");
        let messages = chat["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1]["text"], "complete reply");
        assert_eq!(
            request(
                &app,
                "POST",
                &send,
                json!({"message":"different","requestId":"first"})
            )
            .await
            .0,
            409
        );
        assert_eq!(request(&app, "POST", &send, prompt).await.0, 200);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("calls.txt"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(
            request(
                &app,
                "POST",
                &send,
                json!({"message":"wait","requestId":"second"})
            )
            .await
            .0,
            200
        );
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if std::fs::read_to_string(temp.path().join("calls.txt"))
                    .unwrap()
                    .lines()
                    .count()
                    == 2
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(request(&app, "DELETE", &uri, Value::Null).await.0, 409);
        assert_eq!(
            request(&app, "POST", &format!("{uri}/stop"), json!({}))
                .await
                .0,
            200
        );
        let stopped = finished(&app, &uri).await;
        assert!(stopped["error"].as_str().unwrap().contains("stopped"));
        let calls = std::fs::read_to_string(temp.path().join("calls.txt")).unwrap();
        assert!(
            calls
                .lines()
                .nth(1)
                .unwrap()
                .contains("resume saved-thread")
        );
        state.shutdown.cancel();
        state.assistants.drain().await;
        let restart = AppState::new(temp.path(), TOKEN.into()).unwrap();
        let (_, saved) = request(&router(restart), "GET", &uri, Value::Null).await;
        assert_eq!(saved["messages"], stopped["messages"]);
        assert_eq!(request(&app, "DELETE", &uri, Value::Null).await.0, 200);
    }
}
#[tokio::test]
async fn malformed_requests_are_json_and_workspace_ownership_is_enforced() {
    let (_temp, state, app) = fixture("codex");
    let (status, body) = request(
        &app,
        "POST",
        "/api/ai/chats",
        json!({"project":"demo","provider":"codex","unknown":true}),
    )
    .await;
    assert_eq!(status, 400);
    assert!(body["error"].is_string());
    let (_, one) = request(
        &app,
        "POST",
        "/api/ai/chats",
        json!({"project":"demo","provider":"codex"}),
    )
    .await;
    let (_, two) = request(
        &app,
        "POST",
        "/api/ai/chats",
        json!({"project":"demo","provider":"codex"}),
    )
    .await;
    let first = format!("/api/ai/chats/{}", one["id"].as_str().unwrap());
    let second = format!("/api/ai/chats/{}", two["id"].as_str().unwrap());
    assert_eq!(
        request(
            &app,
            "POST",
            &format!("{first}/message"),
            json!({"message":"wait","requestId":"one"})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        request(
            &app,
            "POST",
            &format!("{second}/message"),
            json!({"message":"hello","requestId":"two"})
        )
        .await
        .0,
        409
    );
    state.shutdown.cancel();
    finished(&app, &first).await;
}
