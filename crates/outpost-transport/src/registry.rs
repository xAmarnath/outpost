use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use outpost_core::pairing::{host_id, valid_identifier};
use russh::keys::{
    PrivateKey, PublicKey,
    ssh_encoding::{Decode, Encode},
    ssh_key::Signature,
};
use serde::{Deserialize, Serialize};
use signature::{Signer, Verifier};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostRecord {
    pub host_id: String,
    pub pair_id: String,
    pub sealed: String,
    pub last_seen: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Registration {
    pub host_id: String,
    pub pair_id: String,
    pub sealed: String,
    pub public_key: String,
    pub signature: String,
}

pub fn registration_proof(session_id: &[u8], registration: &Registration) -> Vec<u8> {
    let mut proof = b"outpost-register-v1\0".to_vec();
    proof.extend_from_slice(session_id);
    proof.extend_from_slice(
        format!(
            "{}\n{}\n{}",
            registration.host_id, registration.pair_id, registration.sealed
        )
        .as_bytes(),
    );
    proof
}

impl Registration {
    pub fn sign(&mut self, key: &PrivateKey, session_id: &[u8]) -> Result<()> {
        let signature: Signature = key.try_sign(&registration_proof(session_id, self))?;
        let mut bytes = Vec::new();
        signature.encode(&mut bytes)?;
        self.signature = STANDARD.encode(bytes);
        Ok(())
    }

    pub fn verify(&self, session_id: &[u8]) -> Result<()> {
        if !valid_identifier(&self.host_id)
            || !valid_identifier(&self.pair_id)
            || self.sealed.len() > 16384
            || self.public_key.len() > 4096
            || self.signature.len() > 4096
        {
            bail!("Invalid registration");
        }
        let sealed = STANDARD.decode(&self.sealed)?;
        if sealed.len() < 29 {
            bail!("Invalid encrypted profile");
        }
        let raw = STANDARD.decode(&self.public_key)?;
        let key = PublicKey::from_bytes(&raw)?;
        if host_id(&raw) != self.host_id {
            bail!("Host identity mismatch");
        }
        let raw_signature = STANDARD.decode(&self.signature)?;
        let mut reader = raw_signature.as_slice();
        let signature = Signature::decode(&mut reader)?;
        if !reader.is_empty() {
            bail!("Invalid signature encoding");
        }
        Verifier::verify(&key, &registration_proof(session_id, self), &signature)
            .context("Host proof rejected")?;
        Ok(())
    }
}

#[derive(Clone, Serialize)]
pub struct DiscoveryRecord {
    #[serde(flatten)]
    pub record: HostRecord,
    pub online: bool,
}

#[derive(Clone)]
struct LiveHost {
    owner: u64,
    address: Option<SocketAddr>,
}

pub struct Registry {
    path: PathBuf,
    hosts: BTreeMap<String, HostRecord>,
    live: BTreeMap<String, LiveHost>,
    dirty: bool,
}

pub fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Registry {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let mut hosts = BTreeMap::new();
        if path.exists() {
            if fs::metadata(&path)?.len() > 4 * 1024 * 1024 {
                bail!("Relay registry exceeds size limit");
            }
            let records: Vec<HostRecord> = serde_json::from_slice(&fs::read(&path)?)?;
            if records.len() > 128 {
                bail!("Too many registered hosts");
            }
            for record in records {
                if !valid_identifier(&record.host_id)
                    || !valid_identifier(&record.pair_id)
                    || record.sealed.len() > 16384
                {
                    bail!("Invalid saved host record");
                }
                if hosts.insert(record.host_id.clone(), record).is_some() {
                    bail!("Duplicate host identity in registry");
                }
            }
        }
        Ok(Self {
            path,
            hosts,
            live: BTreeMap::new(),
            dirty: false,
        })
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let parent = self.path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let bytes = serde_json::to_vec(&self.hosts.values().collect::<Vec<_>>())?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary.persist(&self.path).map_err(|e| e.error)?;
        self.dirty = false;
        Ok(())
    }

    pub fn register(
        &mut self,
        owner: u64,
        request: &Registration,
        session_id: &[u8],
    ) -> Result<String> {
        request.verify(session_id)?;
        if self
            .live
            .get(&request.host_id)
            .is_some_and(|live| live.owner != owner)
        {
            bail!("Host already connected");
        }
        if self
            .hosts
            .values()
            .any(|host| host.host_id != request.host_id && host.pair_id == request.pair_id)
        {
            bail!("Pairing code is already used by another host");
        }
        if !self.hosts.contains_key(&request.host_id) && self.hosts.len() >= 128 {
            bail!("Registered host limit reached");
        }
        let record = HostRecord {
            host_id: request.host_id.clone(),
            pair_id: request.pair_id.clone(),
            sealed: request.sealed.clone(),
            last_seen: unix_time(),
        };
        let old = self.hosts.insert(request.host_id.clone(), record);
        self.dirty = true;
        if let Err(error) = self.checkpoint() {
            if let Some(old) = old {
                self.hosts.insert(request.host_id.clone(), old);
            } else {
                self.hosts.remove(&request.host_id);
            }
            return Err(error);
        }
        self.live.insert(
            request.host_id.clone(),
            LiveHost {
                owner,
                address: None,
            },
        );
        Ok(request.host_id.clone())
    }

    pub fn online(&mut self, owner: u64, id: &str, address: Option<SocketAddr>) {
        if let Some(live) = self.live.get_mut(id).filter(|live| live.owner == owner) {
            live.address = address;
        }
        self.heartbeat(owner, id);
    }

    pub fn heartbeat(&mut self, owner: u64, id: &str) {
        if self.live.get(id).is_some_and(|live| live.owner == owner)
            && let Some(host) = self.hosts.get_mut(id)
        {
            host.last_seen = unix_time();
            self.dirty = true;
        }
    }

    pub fn offline(&mut self, owner: u64, id: &str) -> Result<()> {
        self.heartbeat(owner, id);
        if self.live.get(id).is_some_and(|live| live.owner == owner) {
            self.live.remove(id);
        }
        self.checkpoint()
    }

    pub fn route(&self, id: &str, credential: &str) -> Option<SocketAddr> {
        let host = self.hosts.get(id)?;
        if !crate::identity::token_matches(&host.pair_id, credential) {
            return None;
        }
        self.live.get(id)?.address
    }

    pub fn single_route(&self) -> Option<SocketAddr> {
        if self.live.len() == 1 {
            self.live.values().next()?.address
        } else {
            None
        }
    }

    pub fn discover(&self, ids: &[String]) -> Result<Vec<DiscoveryRecord>> {
        if ids.is_empty() || ids.len() > 32 || ids.iter().any(|id| !valid_identifier(id)) {
            bail!("Provide up to 32 valid pairing IDs");
        }
        Ok(self
            .hosts
            .values()
            .filter(|host| ids.contains(&host.pair_id))
            .map(|host| DiscoveryRecord {
                record: host.clone(),
                online: self
                    .live
                    .get(&host.host_id)
                    .is_some_and(|live| live.address.is_some()),
            })
            .collect())
    }
}
