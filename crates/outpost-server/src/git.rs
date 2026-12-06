use crate::{AppState, Result, conflict, invalid};
use axum::{
    Json, Router,
    extract::{Query, State},
    routing::{get, post},
};
use outpost_core::{fs::atomic_write, models::Request, validation};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

#[derive(Default, Deserialize)]
pub struct GitQuery {
    pub project: String,
    #[serde(default)]
    pub diffs: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub staged: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub skip: usize,
    #[serde(default, rename = "ref")]
    pub reference: String,
}
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/worktree", post(worktree))
        .route("/api/git", get(status).post(action))
        .route("/api/git/diff", get(file_diff))
        .route("/api/git/history", get(history))
        .route("/api/git/commit", get(commit))
        .route("/api/git/stashes", get(stashes))
        .route("/api/git/stash", get(stash))
        .route("/api/git/stash/apply", post(stash_apply))
}
pub async fn install_hook(s: &AppState, project: &str) -> Result<()> {
    s.git(project, &["config", "extensions.worktreeConfig", "true"])
        .await?;
    s.workspace.root().create_dir_all(".wfy/hooks")?;
    let dir = s.workspace.root().open_dir(".wfy/hooks")?;
    let hook=b"#!/bin/sh\nset -eu\nmigration=$(git config --worktree --get wfy.migration || true)\nwhile read -r local_ref local_sha remote_ref remote_sha; do\n case \"$remote_ref\" in refs/heads/main|refs/heads/master) echo 'Outpost: direct pushes to main/master are blocked. Open a PR.' >&2; exit 1;; esac\n if [ \"$migration\" = true ] && [ \"${WFY_MIGRATION_APPROVED:-}\" != yes ]; then\n  echo 'Outpost: migration push requires explicit team approval in the app.' >&2; exit 1\n fi\ndone\n";
    atomic_write(&dir, "pre-push", hook, true)?;
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt;
        dir.set_permissions("pre-push", cap_std::fs::Permissions::from_mode(0o700))?;
    }
    s.git(
        project,
        &[
            "config",
            "core.hooksPath",
            &s.workspace
                .root_path()
                .join(".wfy/hooks")
                .to_string_lossy()
                .replace('\\', "/"),
        ],
    )
    .await?;
    Ok(())
}
async fn worktree(State(s): State<Arc<AppState>>, Json(q): Json<Request>) -> Result<Json<Value>> {
    crate::files::validate_project(&q.name)?;
    if q.name == q.project {
        return Err(invalid("choose a distinct workspace name"));
    }
    let _guard = s.project_lock(&q.project).await;
    s.project_path(&q.project)?;
    let migration = q.kind == "migration";
    if !migration && s.is_migration(&q.project).await? {
        return Err(invalid(
            "feature workspaces cannot inherit migration commits",
        ));
    }
    let branch = if migration {
        s.config().migration_branch
    } else {
        q.branch
    };
    if !validation::branch_name(&branch) {
        return Err(invalid("invalid branch name"));
    }
    if !migration && (s.protected(&branch) || branch == s.config().migration_branch) {
        return Err(invalid("choose a feature branch name"));
    }
    // Git worktree add otherwise accepts an existing empty directory.
    if s.workspace.root().symlink_metadata(&q.name).is_ok() {
        return Err(conflict("workspace destination already exists"));
    }
    install_hook(&s, &q.project).await?;
    let destination = s
        .workspace
        .root_path()
        .join(&q.name)
        .to_string_lossy()
        .into_owned();
    if migration {
        if s.git(
            &q.project,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .await
        .is_ok()
        {
            s.git(
                &q.project,
                &["worktree", "add", "--", &destination, &branch],
            )
            .await?;
        } else {
            s.git(
                &q.project,
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/remotes/origin/{branch}"),
                ],
            )
            .await
            .map_err(|_| {
                invalid("migration branch must already exist locally or on origin; fetch first")
            })?;
            s.git(
                &q.project,
                &[
                    "worktree",
                    "add",
                    "-b",
                    &branch,
                    "--",
                    &destination,
                    &format!("origin/{branch}"),
                ],
            )
            .await?;
        }
    } else {
        s.git(
            &q.project,
            &["worktree", "add", "-b", &branch, "--", &destination, "HEAD"],
        )
        .await?;
    }
    s.git(
        &q.name,
        &[
            "config",
            "--worktree",
            "wfy.migration",
            if migration { "true" } else { "false" },
        ],
    )
    .await?;
    Ok(Json(json!({"name":q.name})))
}
async fn status(State(s): State<Arc<AppState>>, Query(q): Query<GitQuery>) -> Result<Json<Value>> {
    let _guard = s.project_lock(&q.project).await;
    let text = s
        .git(&q.project, &["status", "--porcelain=v1", "-z"])
        .await?;
    let parts: Vec<_> = text.split('\0').collect();
    let mut files = Vec::new();
    let mut index = 0;
    while index < parts.len() {
        let item = parts[index];
        index += 1;
        if item.len() < 4 {
            continue;
        }
        files.push(json!({"status":&item[..2],"path":&item[3..]}));
        if item[..2].contains(['R', 'C']) {
            index += 1;
        }
    }
    let branch = s.branch(&q.project).await?;
    let branches = s
        .git(&q.project, &["branch", "--format=%(refname:short)"])
        .await?;
    let log = s
        .git(&q.project, &["log", "-8", "--format=%h %s"])
        .await
        .unwrap_or_default();
    let (diff, staged) = if q.diffs == "true" {
        (
            s.git(
                &q.project,
                &["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--"],
            )
            .await?,
            s.git(
                &q.project,
                &[
                    "diff",
                    "--cached",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--",
                ],
            )
            .await?,
        )
    } else {
        (String::new(), String::new())
    };
    Ok(Json(
        json!({"branch":branch,"protected":s.protected(&branch),"migration":s.is_migration(&q.project).await?,"files":files,"branches":branches.lines().collect::<Vec<_>>(),"diff":diff,"stagedDiff":staged,"log":log}),
    ))
}
async fn action(State(s): State<Arc<AppState>>, Json(q): Json<Request>) -> Result<Json<Value>> {
    let _guard = s.project_lock(&q.project).await;
    let branch = s.branch(&q.project).await?;
    let migration = s.is_migration(&q.project).await?;
    let settings = s.config();
    let output = match q.action.as_str() {
        "fetch" => s.git(&q.project, &["fetch", "--prune", "origin"]).await?,
        "pull" => s.git(&q.project, &["pull", "--ff-only"]).await?,
        "stage" | "unstage" => {
            if q.paths.is_empty() {
                return Err(invalid("select files first"));
            }
            for path in &q.paths {
                if validation::relative_path(path)?.as_os_str().is_empty() {
                    return Err(invalid("select individual files"));
                }
            }
            let mut args = if q.action == "stage" {
                vec!["--literal-pathspecs", "add", "--"]
            } else {
                vec!["--literal-pathspecs", "restore", "--staged", "--"]
            };
            args.extend(q.paths.iter().map(String::as_str));
            s.git(&q.project, &args).await?
        }
        "commit" => {
            if branch.is_empty() || s.protected(&branch) {
                return Err(invalid(
                    "create or switch to a feature workspace before committing",
                ));
            }
            if q.message.trim().is_empty() {
                return Err(invalid("commit message is required"));
            }
            s.git(&q.project, &["commit", "-m", &q.message]).await?
        }
        "switch" | "branch" => {
            if migration {
                return Err(invalid("migration workspaces stay on the migration branch"));
            }
            if q.branch == settings.migration_branch {
                return Err(invalid("open migration branches in a separate workspace"));
            }
            if !validation::branch_name(&q.branch) {
                return Err(invalid("invalid branch name"));
            }
            if !s
                .git(&q.project, &["status", "--porcelain"])
                .await?
                .is_empty()
            {
                return Err(conflict(
                    "commit or stash changes before switching branches",
                ));
            }
            if q.action == "branch" {
                if s.protected(&q.branch) {
                    return Err(invalid("cannot create a protected branch"));
                }
                s.git(&q.project, &["switch", "-c", &q.branch, "--"])
                    .await?
            } else {
                s.git(&q.project, &["switch", "--", &q.branch]).await?
            }
        }
        "stash" => {
            let before = s
                .git(&q.project, &["rev-parse", "--verify", "refs/stash"])
                .await
                .unwrap_or_default();
            let label = if q.message.trim().is_empty() {
                "Saved work"
            } else {
                q.message.trim()
            };
            let output = s
                .git(
                    &q.project,
                    &["stash", "push", "--include-untracked", "-m", label],
                )
                .await?;
            if let Ok(after) = s
                .git(&q.project, &["rev-parse", "--verify", "refs/stash"])
                .await
                && before != after
            {
                s.workspace.root().create_dir_all(".wfy/stashes")?;
                let dir = s.workspace.root().open_dir(".wfy/stashes")?;
                atomic_write(
                    &dir,
                    &format!("{}.json", after.trim()),
                    &serde_json::to_vec(&json!({"project":q.project,"migration":migration}))?,
                    true,
                )?;
            }
            output
        }
        "stash-pop" => {
            return Err(invalid(
                "inspect a stash and apply it; automatic pop is disabled",
            ));
        }
        "push" => {
            if branch.is_empty() || s.protected(&branch) {
                return Err(invalid(
                    "direct pushes to protected branches are blocked; open a PR",
                ));
            }
            if migration && !q.approved {
                return Err(invalid("confirm team approval before pushing migrations"));
            }
            let extra = if migration {
                vec![("WFY_MIGRATION_APPROVED", "yes")]
            } else {
                vec![]
            };
            crate::process::run(
                &s.project_path(&q.project)?,
                "git",
                &[
                    "push".into(),
                    "--set-upstream".into(),
                    "origin".into(),
                    format!("HEAD:refs/heads/{branch}"),
                ],
                &settings,
                &extra,
                Duration::from_secs(90),
                s.shutdown.child_token(),
            )
            .await?
            .success_text()?
        }
        "pr" => {
            if migration || branch.is_empty() || s.protected(&branch) || branch == settings.pr_base
            {
                return Err(invalid("PRs must originate from a feature workspace"));
            }
            if q.title.trim().is_empty() {
                return Err(invalid("PR title is required"));
            }
            s.run(
                &q.project,
                "gh",
                &[
                    "pr".into(),
                    "create".into(),
                    "--base".into(),
                    settings.pr_base,
                    "--head".into(),
                    branch,
                    "--title".into(),
                    q.title,
                    "--body".into(),
                    q.body,
                ],
                Duration::from_secs(90),
            )
            .await?
            .success_text()?
        }
        _ => return Err(invalid("unknown Git action")),
    };
    Ok(Json(json!({"output":output})))
}
pub fn diff_response(diff: String, truncated: bool) -> Value {
    let (mut added, mut deleted, mut in_hunk) = (0, 0, false);
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
        }
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if in_hunk && line.starts_with('+') {
            added += 1;
        }
        if in_hunk && line.starts_with('-') {
            deleted += 1;
        }
    }
    json!({"diff":diff,"additions":added,"deletions":deleted,"truncated":truncated})
}
async fn diff_command(s: &AppState, project: &str, args: &[&str]) -> Result<Value> {
    let output = s
        .run(
            project,
            "git",
            &args.iter().map(|s| (*s).into()).collect::<Vec<_>>(),
            Duration::from_secs(20),
        )
        .await?;
    if output.code != 0 {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(diff_response(output.text(), output.truncated))
}
async fn file_diff(
    State(s): State<Arc<AppState>>,
    Query(q): Query<GitQuery>,
) -> Result<Json<Value>> {
    if validation::relative_path(&q.path)?.as_os_str().is_empty() {
        return Err(invalid("select a file"));
    }
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
    ];
    if q.staged == "true" {
        args.push("--cached");
    }
    args.extend(["--", &q.path]);
    let mut response = diff_command(&s, &q.project, &args).await?;
    if response["diff"] == ""
        && q.staged != "true"
        && !s
            .git(
                &q.project,
                &[
                    "--literal-pathspecs",
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "--",
                    &q.path,
                ],
            )
            .await?
            .trim()
            .is_empty()
    {
        let content = s.workspace.read_text(&q.project, &q.path)?;
        if content.len() > 512 << 10 {
            return Err(invalid("untracked preview is limited to 512 KiB"));
        }
        let diff = if content.is_empty() {
            "Empty file added\n".into()
        } else {
            let lines: Vec<_> = content.trim_end_matches('\n').split('\n').collect();
            format!("@@ -0,0 +1,{} @@\n+{}\n", lines.len(), lines.join("\n+"))
        };
        response = diff_response(diff, false);
    }
    Ok(Json(response))
}
async fn history(State(s): State<Arc<AppState>>, Query(q): Query<GitQuery>) -> Result<Json<Value>> {
    if q.skip > 10000 {
        return Err(invalid("invalid history offset"));
    }
    let skip = format!("--skip={}", q.skip);
    let mut args = vec![
        "--literal-pathspecs",
        "log",
        "-z",
        "--max-count=40",
        &skip,
        "--format=%H%x00%h%x00%an%x00%aI%x00%s",
    ];
    if !q.reference.is_empty() {
        if !validation::object_id(&q.reference) {
            return Err(invalid("invalid history reference"));
        }
        s.git(
            &q.project,
            &["merge-base", "--is-ancestor", &q.reference, "HEAD"],
        )
        .await
        .map_err(|_| conflict("branch history changed; refresh before loading more"))?;
        args.push(&q.reference);
    }
    if !q.path.is_empty() {
        validation::relative_path(&q.path)?;
        args.extend(["--", &q.path]);
    }
    let text = match s.git(&q.project, &args).await {
        Ok(value) => value,
        Err(error) => {
            if s.git(&q.project, &["rev-parse", "--verify", "HEAD"])
                .await
                .is_err()
            {
                return Ok(Json(json!([])));
            }
            return Err(error);
        }
    };
    let fields: Vec<_> = text.split('\0').collect();
    let items: Vec<_> = fields
        .as_chunks::<5>()
        .0
        .iter()
        .filter(|f| validation::object_id(f[0]))
        .map(|f| json!({"id":f[0],"short":f[1],"author":f[2],"date":f[3],"title":f[4]}))
        .collect();
    Ok(Json(json!(items)))
}
async fn commit(State(s): State<Arc<AppState>>, Query(q): Query<GitQuery>) -> Result<Json<Value>> {
    if !validation::object_id(&q.id) {
        return Err(invalid("select a commit from history"));
    }
    s.git(&q.project, &["merge-base", "--is-ancestor", &q.id, "HEAD"])
        .await
        .map_err(|_| invalid("commit is not in this workspace's history"))?;
    Ok(Json(
        diff_command(
            &s,
            &q.project,
            &[
                "show",
                "--format=fuller",
                "--diff-merges=first-parent",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                &q.id,
                "--",
            ],
        )
        .await?,
    ))
}
async fn stash_list(s: &AppState, project: &str) -> Result<Vec<Value>> {
    let text = s
        .git(
            project,
            &["stash", "list", "-z", "--format=%H%x00%gd%x00%gs"],
        )
        .await?;
    let fields: Vec<_> = text.split('\0').collect();
    let mut items = Vec::new();
    for f in fields.as_chunks::<3>().0 {
        if !validation::object_id(f[0]) {
            continue;
        }
        let origin = s
            .workspace
            .root()
            .read(format!(".wfy/stashes/{}.json", f[0]))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or(Value::Null);
        let kind = if origin["project"].as_str().is_none() {
            "unknown"
        } else if origin["migration"].as_bool() == Some(true) {
            "migration"
        } else {
            "feature"
        };
        items.push(json!({"id":f[0],"ref":f[1],"title":f[2],"origin":origin["project"].as_str().unwrap_or_default(),"kind":kind}));
    }
    Ok(items)
}
async fn stashes(State(s): State<Arc<AppState>>, Query(q): Query<GitQuery>) -> Result<Json<Value>> {
    Ok(Json(json!(stash_list(&s, &q.project).await?)))
}
async fn valid_stash(s: &AppState, project: &str, id: &str) -> Result<Value> {
    if !validation::object_id(id) {
        return Err(invalid("invalid stash ID"));
    }
    stash_list(s, project)
        .await?
        .into_iter()
        .find(|item| item["id"] == id)
        .ok_or_else(|| {
            outpost_core::error::Error::NotFound("stash no longer exists; refresh the list".into())
                .into()
        })
}
async fn stash(State(s): State<Arc<AppState>>, Query(q): Query<GitQuery>) -> Result<Json<Value>> {
    valid_stash(&s, &q.project, &q.id).await?;
    Ok(Json(
        diff_command(
            &s,
            &q.project,
            &[
                "stash",
                "show",
                "--patch",
                "--include-untracked",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                &q.id,
            ],
        )
        .await?,
    ))
}
async fn stash_apply(
    State(s): State<Arc<AppState>>,
    Json(q): Json<Request>,
) -> Result<Json<Value>> {
    let _guard = s.project_lock(&q.project).await;
    let branch = s.branch(&q.project).await?;
    if s.is_migration(&q.project).await? || branch.is_empty() || s.protected(&branch) {
        return Err(invalid("open a feature branch before applying a stash"));
    }
    if valid_stash(&s, &q.project, &q.id).await?["kind"] != "feature" {
        return Err(invalid(
            "only stashes saved by Outpost from feature workspaces can be applied here",
        ));
    }
    if !s
        .git(&q.project, &["status", "--porcelain"])
        .await?
        .is_empty()
    {
        return Err(conflict(
            "commit or stash current changes before applying a saved stash",
        ));
    }
    let output = s
        .git(&q.project, &["stash", "apply", &q.id])
        .await
        .map_err(|e| conflict(e.0.to_string()))?;
    Ok(Json(
        json!({"output":output,"message":"Stash applied and retained in the stash list"}),
    ))
}
