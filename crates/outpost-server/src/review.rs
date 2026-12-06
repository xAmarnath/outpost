use crate::{AppState, Result, invalid};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
use serde::Deserialize;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
#[derive(Deserialize)]
struct PullQuery {
    project: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    q: String,
}
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/pulls", get(list))
        .route("/api/pulls/{number}", get(detail))
        .route("/api/pulls/{number}/diff", get(diff))
}
async fn github(s: &AppState, project: &str, args: Vec<String>) -> Result<Value> {
    let text = s
        .run(project, "gh", &args, Duration::from_secs(45))
        .await?
        .success_text()
        .map_err(|e| {
            invalid(format!(
                "GitHub: connect your account and check repository access: {}",
                e.0
            ))
        })?;
    serde_json::from_str(&text).map_err(Into::into)
}
async fn list(State(s): State<Arc<AppState>>, Query(q): Query<PullQuery>) -> Result<Json<Value>> {
    let state = if q.state.is_empty() { "open" } else { &q.state };
    if !["open", "closed", "merged", "all"].contains(&state) {
        return Err(invalid("invalid pull request state"));
    }
    if q.q.len() > 200 {
        return Err(invalid("search query is too long"));
    }
    let mut args: Vec<String> = [
        "pr",
        "list",
        "--state",
        state,
        "--limit",
        "100",
        "--json",
        "number,title,state,isDraft,author,headRefName,baseRefName,updatedAt,url",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if !q.q.trim().is_empty() {
        args.extend(["--search".into(), q.q]);
    }
    Ok(Json(github(&s, &q.project, args).await?))
}
async fn detail(
    State(s): State<Arc<AppState>>,
    Path(number): Path<u64>,
    Query(q): Query<PullQuery>,
) -> Result<Json<Value>> {
    if number == 0 {
        return Err(invalid("invalid pull request number"));
    }
    Ok(Json(github(&s,&q.project,vec!["pr".into(),"view".into(),number.to_string(),"--json".into(),"number,title,body,state,isDraft,author,headRefName,baseRefName,additions,deletions,changedFiles,files,comments,statusCheckRollup,reviewDecision,url,updatedAt".into()]).await?))
}
async fn diff(
    State(s): State<Arc<AppState>>,
    Path(number): Path<u64>,
    Query(q): Query<PullQuery>,
) -> Result<Json<Value>> {
    if number == 0 {
        return Err(invalid("invalid pull request number"));
    }
    let output = s
        .run(
            &q.project,
            "gh",
            &[
                "pr".into(),
                "diff".into(),
                number.to_string(),
                "--color".into(),
                "never".into(),
            ],
            Duration::from_secs(45),
        )
        .await?;
    if output.code != 0 {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(Json(crate::git::diff_response(
        output.text(),
        output.truncated,
    )))
}
