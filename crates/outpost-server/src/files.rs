use crate::{AppState, Result, conflict, invalid};
use axum::{
    Json, Router,
    extract::{Query, State},
    routing::{get, post},
};
use outpost_core::{
    error::Error,
    fs::{atomic_write, random_id},
    models::{Entry, Project, RecoveryItem, Request, Settings},
    revision::content_revision,
    validation,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Default, Deserialize)]
pub struct FileQuery {
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub case: String,
    #[serde(default)]
    pub word: String,
    #[serde(default)]
    pub glob: String,
}
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/projects", get(projects).post(clone_project))
        .route("/api/tree", get(tree))
        .route("/api/file", get(read).put(write))
        .route("/api/files", post(action))
        .route("/api/recovery", get(recovery))
        .route("/api/recovery/restore", post(restore))
        .route("/api/settings", get(settings).put(save_settings))
        .route("/api/search", get(search))
        .route("/api/quick-open", get(quick_open))
}
fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub fn validate_project(name: &str) -> Result<()> {
    if !validation::project_name(name) || validation::relative_path(name).is_err() {
        return Err(invalid("invalid portable project name"));
    }
    Ok(())
}
async fn projects(State(s): State<Arc<AppState>>) -> Result<Json<Vec<Project>>> {
    let mut result = Vec::new();
    for entry in s.workspace.root().entries()? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type()?.is_dir() || s.workspace.project(&name).is_err() {
            continue;
        }
        result.push(Project {
            name: name.clone(),
            branch: s.branch(&name).await?,
            migration: s.is_migration(&name).await?,
        });
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(result))
}
async fn clone_project(
    State(s): State<Arc<AppState>>,
    Json(q): Json<Request>,
) -> Result<Json<Value>> {
    validate_project(&q.name)?;
    let suffix = q
        .url
        .strip_prefix("https://github.com/")
        .or_else(|| q.url.strip_prefix("git@github.com:"))
        .ok_or_else(|| invalid("enter a GitHub HTTPS or SSH repository URL"))?;
    let parts: Vec<_> = suffix.split('/').collect();
    if parts.len() != 2
        || parts.iter().any(|p| {
            p.is_empty()
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
    {
        return Err(invalid("invalid GitHub repository URL"));
    }
    let _guard = s.project_lock(&q.name).await;
    s.workspace.root().create_dir(&q.name)?;
    let result = crate::process::run(
        &s.workspace.root_path().join(&q.name),
        "git",
        &["clone".into(), "--".into(), q.url, ".".into()],
        &s.config(),
        &[],
        Duration::from_secs(180),
        s.shutdown.child_token(),
    )
    .await;
    let result = result.and_then(|o| o.success_text());
    if let Err(error) = result {
        let destination = format!(".wfy/trash/clone-failed-{}-{}", random_id(), q.name);
        let _ = s
            .workspace
            .root()
            .rename(&q.name, s.workspace.root(), destination);
        return Err(error);
    }
    crate::git::install_hook(&s, &q.name).await?;
    Ok(Json(json!({"name":q.name})))
}
async fn tree(
    State(s): State<Arc<AppState>>,
    Query(q): Query<FileQuery>,
) -> Result<Json<Vec<Entry>>> {
    let dir = s.workspace.directory(&q.project, &q.path)?;
    let mut entries = Vec::new();
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.eq_ignore_ascii_case(".git") || name.to_ascii_lowercase().starts_with(".wfy") {
            continue;
        }
        let metadata = entry.metadata()?;
        entries.push(Entry {
            name: name.clone(),
            path: if q.path.is_empty() {
                name
            } else {
                format!("{}/{name}", q.path.trim_end_matches('/'))
            },
            directory: entry.file_type()?.is_dir(),
            size: metadata.len(),
            modified: metadata
                .modified()
                .map(|t| seconds(t.into_std()))
                .unwrap_or(0),
        });
    }
    entries.sort_by(|a, b| b.directory.cmp(&a.directory).then(a.name.cmp(&b.name)));
    Ok(Json(entries))
}
async fn read(State(s): State<Arc<AppState>>, Query(q): Query<FileQuery>) -> Result<Json<Value>> {
    let _guard = s.project_lock(&q.project).await;
    let content = s.workspace.read_text(&q.project, &q.path)?;
    Ok(Json(
        json!({"revision":content_revision(&content),"content":content,"branch":s.workspace_ref(&q.project).await?}),
    ))
}
async fn write(State(s): State<Arc<AppState>>, Json(q): Json<Request>) -> Result<Json<Value>> {
    validation::text_content(q.content.as_bytes())?;
    let _guard = s.project_lock(&q.project).await;
    if !q.branch.is_empty() && s.workspace_ref(&q.project).await? != q.branch {
        return Err(conflict(
            "workspace branch changed; return to the draft's original branch before saving",
        ));
    }
    let revision = s
        .workspace
        .write_text(&q.project, &q.path, &q.content, &q.revision)?;
    Ok(Json(json!({"revision":revision})))
}
async fn action(State(s): State<Arc<AppState>>, Json(q): Json<Request>) -> Result<Json<Value>> {
    let _guard = s.project_lock(&q.project).await;
    let (parent, name) = s.workspace.parent(&q.project, &q.path)?;
    match q.action.as_str() {
        "mkdir" => parent.create_dir(name)?,
        "rename" => {
            let (to, target) = s.workspace.parent(&q.project, &q.target)?;
            rename_no_replace(&parent, &name, &to, &target)?;
        }
        "delete" => {
            let metadata = parent.symlink_metadata(&name)?;
            let id = random_id();
            let folder = format!(".wfy/trash/{id}");
            s.workspace.root().create_dir(&folder)?;
            let trash = s.workspace.root().open_dir(&folder)?;
            let item = RecoveryItem {
                id,
                project: q.project,
                path: q.path,
                deleted: seconds(SystemTime::now()),
                directory: metadata.is_dir(),
            };
            atomic_write(&trash, "info.json", &serde_json::to_vec(&item)?, false)?;
            if let Err(error) = rename_no_replace(&parent, &name, &trash, "content") {
                let _ = trash.remove_file("info.json");
                drop(trash);
                let _ = s.workspace.root().remove_dir(folder);
                return Err(error);
            }
        }
        _ => return Err(invalid("unknown file action")),
    }
    Ok(Json(json!({"ok":true})))
}
async fn recovery(
    State(s): State<Arc<AppState>>,
    Query(q): Query<FileQuery>,
) -> Result<Json<Vec<RecoveryItem>>> {
    s.workspace.project(&q.project)?;
    let mut items = Vec::new();
    let trash = s.workspace.root().open_dir(".wfy/trash")?;
    for entry in trash.entries()? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if !validation::recovery_id(&id) || !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = trash.open_dir(&id)?;
        let Ok(bytes) = dir.read("info.json") else {
            continue;
        };
        let Ok(item) = serde_json::from_slice::<RecoveryItem>(&bytes) else {
            continue;
        };
        if item.id == id && item.project == q.project && dir.symlink_metadata("content").is_ok() {
            items.push(item);
        }
    }
    items.sort_by(|a, b| b.deleted.cmp(&a.deleted).then(a.id.cmp(&b.id)));
    Ok(Json(items))
}
async fn restore(State(s): State<Arc<AppState>>, Json(q): Json<Request>) -> Result<Json<Value>> {
    if !validation::recovery_id(&q.id) {
        return Err(invalid("invalid recovery item"));
    }
    let _guard = s.project_lock(&q.project).await;
    let trash = s
        .workspace
        .root()
        .open_dir(format!(".wfy/trash/{}", q.id))?;
    let item: RecoveryItem = serde_json::from_slice(&trash.read("info.json")?)?;
    if item.project != q.project || item.id != q.id {
        return Err(Error::NotFound("recovery item not found in this workspace".into()).into());
    }
    let target = if q.target.is_empty() {
        item.path
    } else {
        q.target
    };
    let relative = validation::relative_path(&target)?;
    // Create missing parents one component at a time; never follow directory links.
    let mut dir = s.workspace.project(&q.project)?;
    if let Some(parent) = relative.parent() {
        for component in parent.components() {
            use cap_fs_ext::DirExt;
            let std::path::Component::Normal(name) = component else {
                return Err(invalid("invalid parent"));
            };
            match dir.create_dir(name) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            dir = dir.open_dir_nofollow(name)?;
        }
    }
    let name = relative
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| invalid("choose a file or folder destination"))?;
    rename_no_replace(&trash, "content", &dir, name)?;
    let _ = trash.remove_file("info.json");
    drop(trash);
    let _ = s
        .workspace
        .root()
        .remove_dir(format!(".wfy/trash/{}", q.id));
    Ok(Json(json!({"path":target})))
}
async fn settings(State(s): State<Arc<AppState>>) -> Result<Json<Settings>> {
    Ok(Json(s.config().response()?))
}
async fn save_settings(
    State(s): State<Arc<AppState>>,
    Json(mut settings): Json<Settings>,
) -> Result<Json<Value>> {
    settings.validate()?;
    let _guard = s.project_lock(".settings").await;
    let expected = settings
        .expected_revision
        .as_deref()
        .or(settings.revision.as_deref())
        .ok_or_else(|| conflict("reload settings before saving; a revision is required"))?;
    if expected != s.config().content_revision()? {
        return Err(conflict(
            "settings changed on another client; reload before saving",
        ));
    }
    s.save_settings(settings)?;
    Ok(Json(serde_json::to_value(s.config().response()?)?))
}
fn searchable(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(|part| !part.starts_with('.'))
}
async fn search(State(s): State<Arc<AppState>>, Query(q): Query<FileQuery>) -> Result<Json<Value>> {
    if !(2..=200).contains(&q.q.chars().count()) || q.glob.chars().count() > 200 {
        return Err(invalid("search text must contain 2–200 characters"));
    }
    let mut args = vec![
        "--json".into(),
        "--fixed-strings".into(),
        "--max-count=10".into(),
        "--max-filesize=1M".into(),
        "--glob=!.wfy*".into(),
    ];
    if q.case != "true" {
        args.push("--ignore-case".into());
    }
    if q.word == "true" {
        args.push("--word-regexp".into());
    }
    if !q.glob.is_empty() {
        args.push(format!("--glob={}", q.glob));
    }
    args.extend(["--".into(), q.q, ".".into()]);
    let output = s
        .run(&q.project, "rg", &args, Duration::from_secs(15))
        .await?;
    if output.code > 1 {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    let mut results = Vec::new();
    for line in output.text().lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event["type"] != "match" {
            continue;
        }
        let path = event["data"]["path"]["text"]
            .as_str()
            .unwrap_or_default()
            .replace('\\', "/");
        let path = path.strip_prefix("./").unwrap_or(&path);
        if !searchable(path) {
            continue;
        }
        results.push(json!({"path":path,"line":event["data"]["line_number"],"text":event["data"]["lines"]["text"].as_str().unwrap_or_default().trim()}));
        if results.len() == 100 {
            break;
        }
    }
    Ok(Json(json!(results)))
}
async fn quick_open(
    State(s): State<Arc<AppState>>,
    Query(q): Query<FileQuery>,
) -> Result<Json<Value>> {
    if q.q.chars().count() > 200 {
        return Err(invalid("file query is too long"));
    }
    let output = s
        .run(
            &q.project,
            "rg",
            &["--files".into(), "--null".into(), "--glob=!.wfy*".into()],
            Duration::from_secs(10),
        )
        .await?;
    if output.code > 1 {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    let query = q.q.to_lowercase();
    let parts: Vec<_> = query.split_whitespace().collect();
    let mut text = output.text();
    if output.truncated && !text.ends_with('\0') {
        text.truncate(text.rfind('\0').map_or(0, |n| n + 1));
    }
    let mut paths: Vec<_> = text
        .split_terminator('\0')
        .filter(|p| {
            searchable(&p.replace('\\', "/")) && parts.iter().all(|q| p.to_lowercase().contains(q))
        })
        .map(|p| p.replace('\\', "/"))
        .collect();
    paths.sort_by(|a, b| a.len().cmp(&b.len()).then(a.cmp(b)));
    paths.truncate(100);
    Ok(Json(json!(paths)))
}

#[cfg(target_os = "linux")]
pub fn rename_no_replace(
    from: &cap_std::fs::Dir,
    source: &str,
    to: &cap_std::fs::Dir,
    target: &str,
) -> Result<()> {
    rustix::fs::renameat_with(from, source, to, target, rustix::fs::RenameFlags::NOREPLACE)
        .map_err(std::io::Error::from)?;
    Ok(())
}
#[cfg(windows)]
pub fn rename_no_replace(
    from: &cap_std::fs::Dir,
    source: &str,
    to: &cap_std::fs::Dir,
    target: &str,
) -> Result<()> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt, OpenOptionsMaybeDirExt};
    use cap_std::fs::{OpenOptions, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    use windows_sys::{
        Wdk::Storage::FileSystem::{
            FILE_RENAME_INFORMATION, FileRenameInformation, NtSetInformationFile,
        },
        Win32::{Foundation::RtlNtStatusToDosError, System::IO::IO_STATUS_BLOCK},
    };
    let mut options = OpenOptions::new();
    options
        .access_mode(DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .follow(FollowSymlinks::No)
        .maybe_dir(true);
    let file = from.open_with(source, &options)?;
    let name: Vec<u16> = target.encode_utf16().collect();
    let bytes = std::mem::size_of::<FILE_RENAME_INFORMATION>() + name.len() * 2;
    let mut storage = vec![0usize; bytes.div_ceil(std::mem::size_of::<usize>())];
    // SAFETY: aligned storage has enough room for FILE_RENAME_INFO and its
    // variable UTF-16 filename; both directory and source handles remain live.
    unsafe {
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        (*info).Anonymous.ReplaceIfExists = false;
        (*info).RootDirectory = to.as_raw_handle();
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), (*info).FileName.as_mut_ptr(), name.len());
        let mut status = IO_STATUS_BLOCK::default();
        let result = NtSetInformationFile(
            file.as_raw_handle(),
            &mut status,
            info.cast(),
            bytes as u32,
            FileRenameInformation,
        );
        if result < 0 {
            return Err(
                std::io::Error::from_raw_os_error(RtlNtStatusToDosError(result) as i32).into(),
            );
        }
    }
    Ok(())
}
#[cfg(not(any(target_os = "linux", windows)))]
pub fn rename_no_replace(
    _from: &cap_std::fs::Dir,
    _source: &str,
    _to: &cap_std::fs::Dir,
    _target: &str,
) -> Result<()> {
    Err(Error::Unsupported("atomic rename is supported on Windows and Linux".into()).into())
}
