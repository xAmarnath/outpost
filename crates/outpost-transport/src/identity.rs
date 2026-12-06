use anyhow::{Context, Result, bail};
use russh::keys::{Algorithm, PrivateKey, ssh_key::LineEnding};
use std::{fs, io::Write, path::Path};

/// Keep existing OpenSSH identity material stable across upgrades.
pub fn load_or_create(path: &Path) -> Result<PrivateKey> {
    match fs::read_to_string(path) {
        Ok(data) => return PrivateKey::from_openssh(data).context("Read SSH host identity"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = path
        .parent()
        .context("SSH identity needs a parent directory")?;
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let encoded = key.to_openssh(LineEnding::LF)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(encoded.as_bytes())?;
    temporary.as_file().sync_all()?;
    match temporary.persist_noclobber(path) {
        Ok(_) => Ok(key),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            PrivateKey::from_openssh(fs::read_to_string(path)?)
                .context("Read existing SSH identity")
        }
        Err(error) => Err(error.error.into()),
    }
}

pub fn authorized_key(path: &Path, supplied: &russh::keys::PublicKey) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if metadata.len() > 1_048_576 {
        return false;
    }
    let Ok(data) = fs::read_to_string(path) else {
        return false;
    };
    data.lines().any(|line| {
        // PublicKey::from_openssh does not accept leading OpenSSH options.
        russh::keys::PublicKey::from_openssh(line.trim())
            .map(|key| key.key_data() == supplied.key_data())
            .unwrap_or(false)
    })
}

pub fn token_matches(expected: &str, supplied: &str) -> bool {
    use subtle::ConstantTimeEq;
    bool::from(expected.as_bytes().ct_eq(supplied.as_bytes()))
}

pub fn require_token(token: &str) -> Result<()> {
    if token.len() < 32 || token.len() > 4096 {
        bail!("Token must contain 32 to 4096 characters");
    }
    Ok(())
}
