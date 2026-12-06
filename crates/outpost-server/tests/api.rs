use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use outpost_server::{AppState, router};
use serde_json::{Value, json};
use std::{path::Path, process::Command, sync::Arc};
use tower::ServiceExt;

const TOKEN: &str = "test-token-with-at-least-thirty-two-characters";
fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
fn fixture() -> (tempfile::TempDir, Arc<AppState>, Router) {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("demo");
    std::fs::create_dir(&project).unwrap();
    git(&project, &["init", "-b", "feature/test"]);
    git(&project, &["config", "user.name", "Outpost Test"]);
    git(&project, &["config", "user.email", "test@example.invalid"]);
    std::fs::write(project.join("one.txt"), "original\n").unwrap();
    git(&project, &["add", "one.txt"]);
    git(&project, &["commit", "-m", "Initial"]);
    let state = AppState::new(tmp.path(), TOKEN.into()).unwrap();
    let app = router(state.clone());
    (tmp, state, app)
}
async fn request(app: Router, method: &str, uri: &str, body: Value) -> (u16, Value) {
    let response = app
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
    let bytes = to_bytes(response.into_body(), 20 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"raw":String::from_utf8_lossy(&bytes)})),
    )
}
async fn ok(app: &Router, method: &str, uri: &str, body: Value) -> Value {
    let (status, body) = request(app.clone(), method, uri, body).await;
    assert_eq!(status, 200, "{method} {uri}: {body}");
    body
}

#[tokio::test]
async fn authentication_and_origin_are_enforced() {
    let (_tmp, _state, app) = fixture();
    for (token, origin, expected) in [
        ("", false, 401),
        ("wrong", false, 401),
        (TOKEN, true, 403),
        (TOKEN, false, 200),
    ] {
        let mut req = Request::builder()
            .uri("/api/health")
            .header("authorization", format!("Bearer {token}"));
        if origin {
            req = req.header("origin", "https://example.invalid");
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), expected);
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
}

#[tokio::test]
async fn concurrent_edits_conflict_and_branch_changes_preserve_content() {
    let (_tmp, _state, app) = fixture();
    let initial = ok(
        &app,
        "GET",
        "/api/file?project=demo&path=one.txt",
        Value::Null,
    )
    .await;
    let first = json!({"project":"demo","path":"one.txt","content":"first","revision":initial["revision"],"branch":"feature/test"});
    let second = json!({"project":"demo","path":"one.txt","content":"second","revision":initial["revision"],"branch":"feature/test"});
    let (a, b) = tokio::join!(
        request(app.clone(), "PUT", "/api/file", first),
        request(app.clone(), "PUT", "/api/file", second)
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    let current = ok(
        &app,
        "GET",
        "/api/file?project=demo&path=one.txt",
        Value::Null,
    )
    .await;
    assert_eq!(request(app.clone(),"PUT","/api/file",json!({"project":"demo","path":"one.txt","content":"unsafe","revision":current["revision"],"branch":"other"})).await.0,409);
    assert_eq!(request(app.clone(),"PUT","/api/file",json!({"project":"demo","path":"one.txt","content":current["content"],"revision":initial["revision"]})).await.0,200);
    for path in ["../secret", ".git/config", "NUL.txt", "a:stream"] {
        assert_eq!(
            request(
                app.clone(),
                "PUT",
                "/api/file",
                json!({"project":"demo","path":path,"content":"unsafe"})
            )
            .await
            .0,
            400
        );
    }
}

#[tokio::test]
async fn rename_delete_restore_never_overwrite_files_or_directories() {
    let (tmp, _state, app) = fixture();
    let project = tmp.path().join("demo");
    std::fs::create_dir(project.join("folder")).unwrap();
    std::fs::write(project.join("folder/child.txt"), "child").unwrap();
    std::fs::write(project.join("other.txt"), "keep").unwrap();
    let collision = request(
        app.clone(),
        "POST",
        "/api/files",
        json!({"project":"demo","action":"rename","path":"one.txt","target":"other.txt"}),
    )
    .await;
    assert_eq!(collision.0, 409, "{collision:?}");
    for path in ["one.txt", "folder"] {
        ok(
            &app,
            "POST",
            "/api/files",
            json!({"project":"demo","action":"delete","path":path}),
        )
        .await;
        assert!(!project.join(path).exists());
        let items = ok(&app, "GET", "/api/recovery?project=demo", Value::Null).await;
        let id = &items[0]["id"];
        assert_eq!(
            request(
                app.clone(),
                "POST",
                "/api/recovery/restore",
                json!({"project":"demo","id":id,"target":"other.txt"})
            )
            .await
            .0,
            409
        );
        ok(
            &app,
            "POST",
            "/api/recovery/restore",
            json!({"project":"demo","id":id}),
        )
        .await;
        assert!(project.join(path).exists());
    }
    assert_eq!(
        std::fs::read_to_string(project.join("folder/child.txt")).unwrap(),
        "child"
    );
    assert_eq!(
        std::fs::read_to_string(project.join("other.txt")).unwrap(),
        "keep"
    );
}

#[tokio::test]
async fn settings_require_current_revision_and_survive_restart() {
    let (tmp, _state, app) = fixture();
    let mut settings = ok(&app, "GET", "/api/settings", Value::Null).await;
    let original = settings.clone();
    settings["gitName"] = json!("Updated User");
    ok(&app, "PUT", "/api/settings", settings).await;
    assert_eq!(
        request(app.clone(), "PUT", "/api/settings", original)
            .await
            .0,
        409
    );
    assert_eq!(
        request(app.clone(), "PUT", "/api/settings", json!({}))
            .await
            .0,
        409
    );
    let restarted = AppState::new(tmp.path(), TOKEN.into()).unwrap();
    assert_eq!(
        serde_json::to_value(restarted.config()).unwrap()["gitName"],
        "Updated User"
    );
}

#[tokio::test]
async fn git_branch_commit_history_worktree_and_retained_stash() {
    let (tmp, _state, app) = fixture();
    ok(
        &app,
        "POST",
        "/api/git",
        json!({"project":"demo","action":"branch","branch":"feature/new"}),
    )
    .await;
    std::fs::write(tmp.path().join("demo/one.txt"), "new\n").unwrap();
    ok(
        &app,
        "POST",
        "/api/git",
        json!({"project":"demo","action":"stage","paths":["one.txt"]}),
    )
    .await;
    let diff = ok(
        &app,
        "GET",
        "/api/git/diff?project=demo&path=one.txt&staged=true",
        Value::Null,
    )
    .await;
    assert_eq!(diff["additions"], 1);
    ok(
        &app,
        "POST",
        "/api/git",
        json!({"project":"demo","action":"commit","message":"Updated"}),
    )
    .await;
    let history = ok(&app, "GET", "/api/git/history?project=demo", Value::Null).await;
    assert_eq!(history.as_array().unwrap().len(), 2);
    ok(
        &app,
        "POST",
        "/api/worktree",
        json!({"project":"demo","name":"second","branch":"feature/second"}),
    )
    .await;
    assert!(tmp.path().join("second/one.txt").exists());
    std::fs::write(tmp.path().join("demo/untracked.txt"), "saved").unwrap();
    ok(
        &app,
        "POST",
        "/api/git",
        json!({"project":"demo","action":"stash","message":"Keep this"}),
    )
    .await;
    let stashes = ok(&app, "GET", "/api/git/stashes?project=demo", Value::Null).await;
    assert_eq!(stashes.as_array().unwrap().len(), 1);
    ok(
        &app,
        "POST",
        "/api/git/stash/apply",
        json!({"project":"demo","id":stashes[0]["id"]}),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("demo/untracked.txt")).unwrap(),
        "saved"
    );
    assert_eq!(
        ok(&app, "GET", "/api/git/stashes?project=demo", Value::Null)
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
