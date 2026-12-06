//! Handle-relative filesystem access. User paths are walked without following symlinks.
use crate::{Result, error::Error, revision::content_revision, validation};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::fs::{Dir, OpenOptions};
use rand::RngCore;
use std::{
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

pub struct Workspace {
    root_path: PathBuf,
    root: Dir,
}

impl Workspace {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let root_path = std::fs::canonicalize(path)?;
        // Git for Windows rejects Win32 verbatim prefixes in worktree arguments.
        #[cfg(windows)]
        let root_path = {
            let text = root_path.to_string_lossy();
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                PathBuf::from(format!(r"\\{rest}"))
            } else if let Some(rest) = text.strip_prefix(r"\\?\") {
                PathBuf::from(rest)
            } else {
                root_path
            }
        };
        let root = Dir::open_ambient_dir(&root_path, cap_std::ambient_authority())?;
        root.create_dir_all(".wfy/trash")?;
        Ok(Self { root_path, root })
    }

    /// Absolute paths are only for external Git/CLI working directories.
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    /// Internal metadata operations remain capability-relative.
    pub fn root(&self) -> &Dir {
        &self.root
    }

    pub fn project(&self, name: &str) -> Result<Dir> {
        if !validation::project_name(name) {
            return Err(Error::InvalidInput("invalid project name".into()));
        }
        let dir = self.root.open_dir_nofollow(name)?;
        if dir.symlink_metadata(".git").is_err() {
            return Err(Error::InvalidInput("project is not a Git workspace".into()));
        }
        Ok(dir)
    }

    /// Each component is opened without following a directory symlink. Keeping
    /// handles live avoids validating an absolute path and reopening it later.
    pub fn directory(&self, project: &str, path: &str) -> Result<Dir> {
        let mut dir = self.project(project)?;
        for component in validation::relative_path(path)?.components() {
            let Component::Normal(name) = component else {
                return Err(Error::InvalidInput("invalid directory component".into()));
            };
            dir = dir.open_dir_nofollow(name)?;
        }
        Ok(dir)
    }

    pub fn parent(&self, project: &str, path: &str) -> Result<(Dir, String)> {
        let relative = validation::relative_path(path)?;
        let name = relative
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| Error::InvalidInput("select a file or subdirectory".into()))?
            .to_owned();
        let parent = relative.parent().unwrap_or(Path::new(""));
        let parent = parent
            .to_str()
            .ok_or_else(|| Error::InvalidInput("invalid UTF-8 path".into()))?;
        // PathBuf uses native separators, while public validation accepts portable paths.
        let dir = self.directory(project, &parent.replace('\\', "/"))?;
        Ok((dir, name))
    }

    pub fn read_text(&self, project: &str, path: &str) -> Result<String> {
        let (dir, name) = self.parent(project, path)?;
        read_text_at(&dir, &name)
    }

    /// Caller serializes saves per project. Existing content is checked before
    /// replacement; creating a file uses a hard-link publication that cannot
    /// overwrite a concurrently created destination.
    pub fn write_text(
        &self,
        project: &str,
        path: &str,
        content: &str,
        expected: &str,
    ) -> Result<String> {
        validation::text_content(content.as_bytes())?;
        let (dir, name) = self.parent(project, path)?;
        let old = match read_text_at(&dir, &name) {
            Ok(value) => Some(value),
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(ref value) = old {
            if expected != content_revision(value) {
                if !expected.is_empty() && value == content {
                    return Ok(content_revision(value));
                }
                return Err(Error::Conflict(
                    "file changed on the server; reload before saving".into(),
                ));
            }
        } else if !expected.is_empty() {
            return Err(Error::Conflict("file was removed remotely".into()));
        }
        atomic_write(&dir, &name, content.as_bytes(), old.is_some())?;
        Ok(content_revision(content))
    }
}

fn read_text_at(dir: &Dir, name: &str) -> Result<String> {
    let mut options = OpenOptions::new();
    // cap-fs-ext's OpenOptionsSyncExt maps nonblock to O_NONBLOCK on Unix.
    // Open first and inspect that same handle: a preliminary path stat alone
    // could race with replacement by a FIFO, whose ordinary open would hang.
    options.read(true).follow(FollowSymlinks::No).nonblock(true);
    let file = dir.open_with(name, &options)?;
    if !file.metadata()?.is_file() {
        return Err(Error::Unsupported(
            "only regular files can be edited".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take((validation::MAX_TEXT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    Ok(validation::text_content(&bytes)?.to_owned())
}

pub fn random_id() -> String {
    let mut bytes = [0_u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Fully write and synchronize before publishing; temporary files are exclusive.
/// `replace=false` is atomic against destination collisions on all platforms.
pub fn atomic_write(dir: &Dir, name: &str, bytes: &[u8], replace: bool) -> Result<()> {
    // This function accepts one basename, not an arbitrary client path.
    if Path::new(name).components().count() != 1
        || name.contains(['/', '\\', '\0'])
        || name == "."
        || name == ".."
    {
        return Err(Error::InvalidInput(
            "atomic write requires a basename".into(),
        ));
    }
    let temp = format!(".wfy-save-{}", random_id());
    let operation = || -> Result<()> {
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = dir.open_with(&temp, &options)?;
        if replace && let Ok(metadata) = dir.symlink_metadata(name) {
            if !metadata.is_file() {
                return Err(Error::Unsupported(
                    "cannot replace a nonregular file".into(),
                ));
            }
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if replace {
            dir.rename(&temp, dir, name)?;
        } else {
            dir.hard_link(&temp, dir, name)?;
        }
        Ok(())
    };
    let result = operation();
    let _ = dir.remove_file(&temp);
    #[cfg(unix)]
    if result.is_ok() {
        // Linux capability directory handles may use O_PATH, which cannot
        // be fsynced. Reopen the held directory for reading, without resolving
        // its original pathname again.
        dir.open(".")?.sync_all()?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, Workspace) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("project/.git")).unwrap();
        let workspace = Workspace::open(tmp.path()).unwrap();
        (tmp, workspace)
    }
    #[test]
    fn save_conflicts_and_lost_response_retry() {
        let (_tmp, workspace) = fixture();
        let first = workspace
            .write_text("project", "one.txt", "first", "")
            .unwrap();
        let second = workspace
            .write_text("project", "one.txt", "second", &first)
            .unwrap();
        assert!(matches!(
            workspace.write_text("project", "one.txt", "third", &first),
            Err(Error::Conflict(_))
        ));
        assert_eq!(
            workspace
                .write_text("project", "one.txt", "second", &first)
                .unwrap(),
            second
        );
        assert_eq!(workspace.read_text("project", "one.txt").unwrap(), "second");
    }
    #[test]
    fn create_collision_never_overwrites() {
        let (_tmp, workspace) = fixture();
        let dir = workspace.project("project").unwrap();
        atomic_write(&dir, "one.txt", b"original", false).unwrap();
        assert!(atomic_write(&dir, "one.txt", b"replacement", false).is_err());
        assert_eq!(dir.read("one.txt").unwrap(), b"original");
    }
    #[test]
    fn concurrent_publication_has_exactly_one_winner() {
        let (_tmp, workspace) = fixture();
        let dir = workspace.project("project").unwrap();
        let outcomes = std::thread::scope(|scope| {
            let mut threads = Vec::new();
            for index in 0..8 {
                let directory = &dir;
                threads.push(scope.spawn(move || {
                    atomic_write(directory, "race.txt", index.to_string().as_bytes(), false).is_ok()
                }));
            }
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(outcomes.iter().filter(|&&won| won).count(), 1);
        let winner = outcomes.iter().position(|&won| won).unwrap();
        assert_eq!(dir.read_to_string("race.txt").unwrap(), winner.to_string());
        assert_eq!(dir.entries().unwrap().count(), 2); // .git and the published file
    }
    #[test]
    fn cannot_read_parent_or_metadata() {
        let (_tmp, workspace) = fixture();
        for path in ["../private", ".git/config", "a/../../x", "C:/secret"] {
            assert!(workspace.read_text("project", path).is_err());
        }
    }
    #[cfg(unix)]
    #[test]
    fn rejects_fifo_reads_and_saves_without_waiting_for_a_writer() {
        let (tmp, workspace) = fixture();
        let fifo = tmp.path().join("project/pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        // A timeout makes a blocking-open regression fail rather than hang
        // the entire test process. No writer is opened to release the FIFO.
        std::thread::spawn(move || {
            let read = workspace.read_text("project", "pipe");
            let save = workspace.write_text("project", "pipe", "replacement", "");
            let _ = sender.send((read, save));
        });
        let (read, save) = receiver
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("FIFO operations must not wait for a writer");
        assert!(matches!(read, Err(Error::Unsupported(_))));
        assert!(matches!(save, Err(Error::Unsupported(_))));
        use std::os::unix::fs::FileTypeExt;
        assert!(
            std::fs::symlink_metadata(fifo)
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }
    #[cfg(unix)]
    #[test]
    fn rejects_file_and_directory_symlinks() {
        use std::os::unix::fs::symlink;
        let (tmp, workspace) = fixture();
        std::fs::write(tmp.path().join("secret"), "secret").unwrap();
        symlink("../secret", tmp.path().join("project/link")).unwrap();
        symlink("..", tmp.path().join("project/parent")).unwrap();
        assert!(workspace.read_text("project", "link").is_err());
        assert!(workspace.read_text("project", "parent/secret").is_err());
    }
}
