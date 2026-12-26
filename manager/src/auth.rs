//! The Manager's certificate, the owner secret for local processes, and the paired devices with their tokens.
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::settings::Paths;
use basalt_common::util::{random_token, read_private, read_private_text, write_atomic, write_private};

pub struct Identity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fingerprint: String,
}

/// Load the certificate, or make a self-signed one on first run. Nothing about it comes from a certificate authority:
/// devices pin its fingerprint.
pub fn identity(paths: &Paths) -> Result<Identity, String> {
    let (cp, kp) = (paths.cert(), paths.cert_key());
    if !cp.exists() || !kp.exists() {
        let names = vec!["localhost".to_string(), crate::settings::hostname()];
        let ck = rcgen::generate_simple_self_signed(names).map_err(|e| e.to_string())?;
        write_atomic(&cp, ck.cert.der())?;
        write_private(&kp, &ck.signing_key.serialize_der())?;
    }
    let cert_der = std::fs::read(&cp).map_err(|e| format!("{}: {e}", cp.display()))?;
    let key_der = read_private(&kp).map_err(|e| format!("{}: {e}", kp.display()))?;
    let fingerprint = hex::encode(Sha256::digest(&cert_der));
    Ok(Identity { cert_der, key_der, fingerprint })
}

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// The secret a local process (the `pair --direct` command, the app in local mode) proves it can read the data folder
/// with. A new one each start.
pub fn new_owner_token(paths: &Paths) -> Result<String, String> {
    let t = random_token();
    write_private(&paths.owner_token(), t.as_bytes())?;
    Ok(t)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub token_sha256: String,
    pub created: u64,
    #[serde(default)]
    pub last_seen: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub created: u64,
    pub last_seen: u64,
}

pub struct Devices {
    paths: Paths,
    list: Mutex<Vec<Device>>,
    owner: String,
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Devices {
    pub fn load(paths: &Paths, owner: String) -> Result<Self, String> {
        let p = paths.devices();
        let list = match read_private_text(&p) {
            Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{}: {e}", p.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", p.display())),
        };
        Ok(Devices { paths: paths.clone(), list: Mutex::new(list), owner })
    }

    fn save(&self, list: &[Device]) -> Result<(), String> {
        let text = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
        write_private(&self.paths.devices(), text.as_bytes())
    }

    /// Add a device and return its token, which is stored only as a hash.
    pub fn add(&self, name: &str) -> Result<(String, String), String> {
        let token = random_token();
        let id = format!("d_{}", &random_token()[..12]);
        let mut list = self.list.lock().unwrap();
        let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
        list.push(Device { id: id.clone(), name, token_sha256: digest(&token), created: now(), last_seen: 0 });
        self.save(&list)?;
        Ok((token, id))
    }

    pub fn remove(&self, id: &str) -> Result<bool, String> {
        let mut list = self.list.lock().unwrap();
        let before = list.len();
        list.retain(|d| d.id != id);
        let removed = list.len() != before;
        if removed {
            self.save(&list)?;
        }
        Ok(removed)
    }

    pub fn views(&self) -> Vec<DeviceView> {
        self.list
            .lock()
            .unwrap()
            .iter()
            .map(|d| DeviceView { id: d.id.clone(), name: d.name.clone(), created: d.created, last_seen: d.last_seen })
            .collect()
    }

    /// Whether the token belongs to a paired device; notes when it was last seen.
    pub fn check(&self, token: &str) -> bool {
        let want = digest(token);
        let mut list = self.list.lock().unwrap();
        match list.iter_mut().find(|d| constant_eq(d.token_sha256.as_bytes(), want.as_bytes())) {
            Some(d) => {
                d.last_seen = now();
                true
            }
            None => false,
        }
    }

    pub fn is_owner(&self, token: &str) -> bool {
        constant_eq(token.as_bytes(), self.owner.as_bytes())
    }
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_pair_check_and_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        let devices = Devices::load(&paths, "owner".into()).unwrap();
        let (token, id) = devices.add("Alex's laptop").unwrap();
        assert!(devices.check(&token));
        assert!(!devices.check("nope"));
        let reloaded = Devices::load(&paths, "owner".into()).unwrap();
        assert!(reloaded.check(&token));
        assert!(!std::fs::read_to_string(paths.devices()).unwrap().contains(&token));
        assert!(reloaded.remove(&id).unwrap());
        assert!(!reloaded.check(&token));
        assert!(reloaded.is_owner("owner") && !reloaded.is_owner("owneR"));
    }

    #[test]
    fn identity_is_made_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        let a = identity(&paths).unwrap();
        let b = identity(&paths).unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.fingerprint.len(), 64);
    }
}
