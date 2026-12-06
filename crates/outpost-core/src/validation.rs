use crate::{Result, error::Error};
use std::path::PathBuf;

pub const MAX_TEXT_BYTES: usize = 2 << 20;

pub fn project_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && relative_path(name).is_ok()
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn session_id(id: &str) -> bool {
    id.starts_with("wfy-") && project_name(id)
}

pub fn thread_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

pub fn object_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn recovery_id(id: &str) -> bool {
    id.len() == 24
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validate portable client paths consistently on Windows and Unix.
/// Returning a relative path is validation, not confinement: callers must use Workspace.
pub fn relative_path(path: &str) -> Result<PathBuf> {
    if path.starts_with('/') || path.contains(['\\', ':', '\0']) {
        return Err(Error::InvalidInput("invalid relative path".into()));
    }
    let mut result = PathBuf::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        let lower = part.to_ascii_lowercase();
        if part == ".." || lower == ".git" || lower.starts_with(".wfy") {
            return Err(Error::InvalidInput("restricted path".into()));
        }
        if part.ends_with(['.', ' '])
            || part.contains(['<', '>', '"', '|', '?', '*'])
            || part.chars().any(char::is_control)
        {
            return Err(Error::InvalidInput("ambiguous or reserved filename".into()));
        }
        let base = lower.split('.').next().unwrap_or_default();
        let device = matches!(base, "con" | "prn" | "aux" | "nul" | "conin$" | "conout$")
            || (base.len() == 4
                && (base.starts_with("com") || base.starts_with("lpt"))
                && base.as_bytes()[3].is_ascii_digit())
            || ["com", "lpt"].iter().any(|prefix| {
                base.strip_prefix(prefix)
                    .is_some_and(|suffix| matches!(suffix, "¹" | "²" | "³"))
            });
        if device {
            return Err(Error::InvalidInput("reserved device filename".into()));
        }
        result.push(part);
    }
    Ok(result)
}

pub fn text_content(bytes: &[u8]) -> Result<&str> {
    if bytes.len() > MAX_TEXT_BYTES {
        return Err(Error::TooLarge("editor supports files up to 2 MiB".into()));
    }
    if bytes.contains(&0) {
        return Err(Error::Unsupported(
            "binary content cannot be edited as text".into(),
        ));
    }
    std::str::from_utf8(bytes)
        .map_err(|_| Error::Unsupported("file is not valid UTF-8 text".into()))
}

/// Validate a branch as a Git ref component without spawning Git.
pub fn branch_name(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 200
        && !branch.starts_with('-')
        && !branch.ends_with('.')
        && branch != "@"
        && branch != "HEAD"
        && !branch.contains("..")
        && !branch.contains("@{")
        && !branch
            .bytes()
            .any(|b| b <= 32 || b == 127 || b"~^:?*[\\".contains(&b))
        && branch
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_escape_and_platform_aliases() {
        for path in [
            "../secret",
            "a/../b",
            "/tmp/x",
            "C:/x",
            "a\\b",
            "a/.GiT/config",
            ".WFY/settings",
            "a/NUL.txt",
            "com1",
            "x.",
            "x ",
            "a:stream",
            "a\0b",
            "COM¹.txt",
            "lpt²",
            "a\nb",
        ] {
            assert!(relative_path(path).is_err(), "accepted {path:?}");
        }
        assert_eq!(
            relative_path("src/./你好.rs").unwrap(),
            PathBuf::from("src/你好.rs")
        );
    }
    #[test]
    fn project_names_reject_platform_aliases() {
        for name in [
            "CON",
            "Nul.txt",
            "aux",
            "PRN.log",
            "COM1",
            "lpt9.txt",
            "COM\u{b9}",
            "COM\u{b2}.txt",
            "lpt\u{b3}",
            "project.",
            "project ",
            "a\nb",
            "a\u{7f}b",
            ".git",
            ".wfy",
            "a/b",
            "a\\b",
            "",
        ] {
            assert!(!project_name(name), "accepted {name:?}");
        }
        for name in ["project", "Project-2.0", "com10", "console", "a_b"] {
            assert!(project_name(name), "rejected {name:?}");
        }
    }
    #[test]
    fn validates_branches_without_option_or_revision_injection() {
        for branch in [
            "-foo", "HEAD~1", "x..y", "a//b", "x.lock", "@{1}", ".secret", "a b",
        ] {
            assert!(!branch_name(branch), "accepted {branch}");
        }
        assert!(branch_name("feature/rust"));
    }
    #[test]
    fn text_limits_are_bytes_and_reject_binary() {
        assert!(text_content(&[0xff]).is_err());
        assert!(text_content(b"a\0b").is_err());
        assert!(text_content(&vec![b'a'; MAX_TEXT_BYTES + 1]).is_err());
        assert_eq!(text_content("😀".as_bytes()).unwrap(), "😀");
    }
}
