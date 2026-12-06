//! Version-one pairing wire contract shared by the host and native clients.
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use pbkdf2::pbkdf2_hmac;
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use crate::{Result, error::Error};

pub struct PairingKeys {
    pub pair_id: String,
    pub profile_key: [u8; 32],
}

impl Drop for PairingKeys {
    fn drop(&mut self) {
        self.profile_key.zeroize();
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingProfile {
    pub host_id: String,
    pub name: String,
    pub user: String,
    pub backend_port: String,
    pub token: String,
    pub public_key: String,
}

#[derive(Serialize, Deserialize)]
pub struct PairingInvitation {
    pub relay: String,
    pub phrase: String,
}

fn invalid(message: &str) -> Error {
    Error::InvalidInput(message.into())
}

pub fn valid_identifier(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn normalized_phrase(phrase: &str) -> Result<Zeroizing<String>> {
    if phrase.len() > 256 {
        return Err(invalid("Pairing code is too long"));
    }
    let normalized = Zeroizing::new(
        phrase
            .chars()
            .filter(|c| *c != '-' && !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase(),
    );
    if normalized.len() != 32 || !normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("Use the generated 32-character pairing code"));
    }
    Ok(normalized)
}

pub fn derive_pairing_keys(phrase: &str) -> Result<PairingKeys> {
    let phrase = normalized_phrase(phrase)?;
    let mut secret = Zeroizing::new([0u8; 32]);
    pbkdf2_hmac::<Sha256>(
        phrase.as_bytes(),
        b"Outpost pairing v1",
        120_000,
        secret.as_mut(),
    );
    let mut lookup = Sha256::new();
    lookup.update(secret.as_ref());
    lookup.update(b"lookup");
    let pair_id = hex::encode(lookup.finalize());
    let mut profile = Sha256::new();
    profile.update(secret.as_ref());
    profile.update(b"profile");
    Ok(PairingKeys {
        pair_id,
        profile_key: profile.finalize().into(),
    })
}

/// Hash the full SSH public-key wire encoding, including its algorithm string.
pub fn host_id(public_key_wire: &[u8]) -> String {
    hex::encode(Sha256::digest(public_key_wire))
}

impl PairingProfile {
    pub fn validate(&self) -> Result<()> {
        let key = STANDARD
            .decode(&self.public_key)
            .map_err(|_| invalid("Invalid laptop public key"))?;
        if !valid_identifier(&self.host_id) || host_id(&key) != self.host_id {
            return Err(invalid("Laptop identity could not be verified"));
        }
        if !(32..=4096).contains(&self.token.len())
            || self
                .backend_port
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .is_none()
            || !(1..=128).contains(&self.user.chars().count())
            || !(1..=100).contains(&self.name.chars().count())
        {
            return Err(invalid("Invalid laptop connection details"));
        }
        Ok(())
    }
}

pub fn encrypt_profile(profile: &PairingProfile, pair_id: &str, key: &[u8; 32]) -> Result<String> {
    let mut nonce = [0u8; 12];
    OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|_| Error::Internal("Secure random generator failed".into()))?;
    encrypt_with_nonce(profile, pair_id, key, &nonce)
}

fn encrypt_with_nonce(
    profile: &PairingProfile,
    pair_id: &str,
    key: &[u8; 32],
    nonce: &[u8; 12],
) -> Result<String> {
    profile.validate()?;
    if !valid_identifier(pair_id) {
        return Err(invalid("Invalid pairing identity"));
    }
    let json = Zeroizing::new(serde_json::to_vec(profile)?);
    let aad = format!("{}\n{}", profile.host_id, pair_id);
    let cipher = Aes256Gcm::new(key.into());
    let encrypted = cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: &json,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| Error::Internal("Could not encrypt pairing profile".into()))?;
    let mut sealed = nonce.to_vec();
    sealed.extend_from_slice(&encrypted);
    let encoded = STANDARD.encode(sealed);
    if encoded.len() > 16384 {
        return Err(invalid("Pairing profile is too large"));
    }
    Ok(encoded)
}

pub fn decrypt_profile(
    host_id: &str,
    pair_id: &str,
    key: &[u8; 32],
    sealed: &str,
) -> Result<PairingProfile> {
    if !valid_identifier(host_id) || !valid_identifier(pair_id) || sealed.len() > 16384 {
        return Err(invalid("Invalid pairing profile"));
    }
    let blob = STANDARD
        .decode(sealed)
        .map_err(|_| invalid("Invalid pairing profile encoding"))?;
    if !(29..=16384).contains(&blob.len()) {
        return Err(invalid("Invalid pairing profile"));
    }
    let aad = format!("{host_id}\n{pair_id}");
    let cipher = Aes256Gcm::new(key.into());
    let json = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&blob[..12]),
                Payload {
                    msg: &blob[12..],
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| invalid("Pairing profile authentication failed"))?,
    );
    let profile: PairingProfile = serde_json::from_slice(&json)?;
    if profile.host_id != host_id {
        return Err(invalid("Pairing identity does not match"));
    }
    profile.validate()?;
    Ok(profile)
}

pub fn pairing_invitation(relay: &str, phrase: &str) -> Result<String> {
    normalized_phrase(phrase)?;
    validate_relay(relay)?;
    let json = Zeroizing::new(serde_json::to_vec(&PairingInvitation {
        relay: relay.into(),
        phrase: phrase.into(),
    })?);
    let invitation = format!("outpost://pair#{}", URL_SAFE_NO_PAD.encode(&json));
    if invitation.len() > 4096 {
        return Err(invalid("Pairing invitation is too long"));
    }
    Ok(invitation)
}

pub fn parse_pairing_invitation(invitation: &str) -> Result<PairingInvitation> {
    if invitation.len() > 4096 {
        return Err(invalid("Pairing invitation is too long"));
    }
    let encoded = invitation
        .strip_prefix("outpost://pair#")
        .ok_or_else(|| invalid("Invalid pairing invitation"))?;
    let json = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(encoded.trim_end_matches('='))
            .map_err(|_| invalid("Invalid pairing invitation encoding"))?,
    );
    let value: PairingInvitation = serde_json::from_slice(&json)?;
    normalized_phrase(&value.phrase)?;
    validate_relay(&value.relay)?;
    Ok(value)
}

fn validate_relay(relay: &str) -> Result<()> {
    let authority = relay
        .strip_prefix("https://")
        .and_then(|tail| tail.split('/').next())
        .unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || relay.chars().any(|c| c.is_whitespace() || c.is_control())
        || relay.contains(['?', '#', '\\'])
    {
        return Err(invalid(
            "Use an HTTPS relay address without credentials or a query",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> PairingProfile {
        let mut wire = vec![0, 0, 0, 11];
        wire.extend_from_slice(b"ssh-ed25519");
        wire.extend_from_slice(&[0, 0, 0, 32]);
        wire.extend_from_slice(&[7u8; 32]);
        PairingProfile {
            host_id: host_id(&wire),
            name: "Laptop".into(),
            user: "outpost".into(),
            backend_port: "8787".into(),
            token: "a".repeat(64),
            public_key: STANDARD.encode(wire),
        }
    }

    #[test]
    fn profile_authenticates_identity_and_rejects_tampering() {
        let p = profile();
        let pair_id = "b".repeat(64);
        let key = [1u8; 32];
        let sealed = encrypt_with_nonce(&p, &pair_id, &key, &[2u8; 12]).unwrap();
        assert_eq!(
            decrypt_profile(&p.host_id, &pair_id, &key, &sealed)
                .unwrap()
                .token,
            p.token
        );
        assert!(decrypt_profile(&p.host_id, &"c".repeat(64), &key, &sealed).is_err());
        assert!(decrypt_profile(&p.host_id, &pair_id, &[3u8; 32], &sealed).is_err());
        let mut blob = STANDARD.decode(&sealed).unwrap();
        *blob.last_mut().unwrap() ^= 1;
        assert!(decrypt_profile(&p.host_id, &pair_id, &key, &STANDARD.encode(blob)).is_err());
    }

    #[test]
    fn invitation_is_private_fragment_and_rejects_insecure_urls() {
        let phrase = "0123456789abcdef0123456789abcdef";
        let invitation =
            pairing_invitation("https://relay.example/.well-known/outpost-relay", phrase).unwrap();
        let parsed = parse_pairing_invitation(&invitation).unwrap();
        assert_eq!(parsed.phrase, phrase);
        assert_eq!(
            parsed.relay,
            "https://relay.example/.well-known/outpost-relay"
        );
        for url in [
            "http://relay.example",
            "https://user:pass@relay.example",
            "https://relay.example?token=x",
        ] {
            assert!(pairing_invitation(url, phrase).is_err());
        }
    }

    #[test]
    fn phrase_rejects_invalid_input_and_normalizes_groups() {
        assert_eq!(
            &*normalized_phrase("0123-4567-89AB-CDEF 0123-4567-89ab-cdef").unwrap(),
            "0123456789abcdef0123456789abcdef"
        );
        assert!(derive_pairing_keys("1234").is_err());
        assert!(derive_pairing_keys(&"a".repeat(257)).is_err());
    }

    #[test]
    fn decrypts_independent_go_v1_fixture() {
        // Generated with Go crypto/aes, crypto/cipher and x/crypto/pbkdf2,
        // using the original host's map[string]string JSON representation.
        let keys = derive_pairing_keys("0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(
            keys.pair_id,
            "89a6a32048baa599139666da07fbeb296f40ae395b6d3fd014813af3718ac470"
        );
        assert_eq!(
            hex::encode(keys.profile_key),
            "de3f98e4c382f66af6dfabe417cd35b378418f0f63d5b11e10990ee4c1a56081"
        );
        let sealed = "AgICAgICAgICAgICOQtvZK21CrFSg9U5bZB8HVY706PUhtpo6oOcub82oU3owckfgWgaaDbzeRHSpliv6gh4IUtYOP4eMljj0CQ4kld7KqD0RQo7gAjw4qdk8BIWpDKQOEmhOWxkbQWxHeEmXCrpihjv+jm2R43/8mgkZePvL/wCPICuzTzsUO8IxkMxBksL55rqDWj8Rj+rKKZyX7YT7fK3RLYLoZXPpdUAKyQnxwmrFcnn7xOJbtqVnC0IXggt43PgWXILF9r/vc0T+HInWT13f+q0Oe6y/k7+QeyS5QxtTKM1dRLNAfPvj54lFloAIVG1XxpZSdEgofBsOjtVVHb5CiERg9Slp6m+mcE6+kdrLM0gCZPZUDF/hu9RQHyW6xWg+Gok6pqvmwmXTLWPfawPwFgGu7yyZgRmUR0=";
        let decrypted = decrypt_profile(
            "80d488456fb62328aebec769fdb823cb7f1bbd61f0eb0426dedba85eb9775a34",
            &keys.pair_id,
            &keys.profile_key,
            sealed,
        )
        .unwrap();
        assert_eq!(decrypted.name, "Laptop");
        assert_eq!(decrypted.backend_port, "8787");
        assert_eq!(decrypted.public_key, profile().public_key);
    }
}
