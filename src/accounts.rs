//! Account credential loading: DAS1 sealed secrets from DeepAI Code homes.
//!
//! Format (reverse-engineered from keyd.py `_refresh_identity`, mirroring the
//! app's secretSeal): file = "DAS1" || nonce(12) || tag(16) || ciphertext,
//! AES-256-GCM with key = sha256("deepai-code saved secret v1").
//! Plaintext JSON carries `apiKey`, `connect:{token,expiresAt}`, `username`.

use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Account {
    pub label: String,
    key: String,
    pub username: String,
    pub is_pro: bool,
    pub connect_expires: String,
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("label", &self.label)
            .field("api_key", &"<redacted>")
            .field("username", &self.username)
            .finish()
    }
}

impl Account {
    pub fn api_key(&self) -> &str {
        &self.key
    }
}

fn decrypt_das1(data: &[u8]) -> Result<String> {
    if data.len() < 32 || &data[..4] != b"DAS1" {
        return Err(anyhow!("not a DAS1 secret"));
    }
    let mut hasher = Sha256::new();
    hasher.update(b"deepai-code saved secret v1");
    let key = hasher.finalize();
    let cipher = Aes256Gcm::new_from_slice(&key)?;
    // Reassemble ciphertext||tag as aes-gcm expects.
    let mut ct = Vec::with_capacity(data.len() - 16);
    ct.extend_from_slice(&data[32..]);
    ct.extend_from_slice(&data[16..32]);
    let pt = cipher
        .decrypt(Nonce::from_slice(&data[4..16]), aes_gcm::aead::Payload { msg: &ct, aad: b"" })
        .map_err(|_| anyhow!("DAS1 decrypt failed"))?;
    Ok(String::from_utf8(pt)?)
}

pub fn load_one(label: &str, path: &Path) -> Result<Account> {
    let data = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let pt = decrypt_das1(&data)?;
    let v: serde_json::Value = serde_json::from_str(&pt)?;
    let api_key = v
        .get("apiKey")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("no apiKey in secret"))?;
    Ok(Account {
        label: label.to_string(),
        key: api_key.to_string(),
        username: v.get("username").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        is_pro: v.get("isPro").and_then(|x| x.as_bool()).unwrap_or(false),
        connect_expires: v
            .get("connect")
            .and_then(|c| c.get("expiresAt"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

/// Encrypt plaintext into DAS1 layout (inverse of decrypt_das1) and write file 0600.
pub fn write_das1(path: &Path, plaintext: &str) -> Result<()> {
    let mut hasher = Sha256::new();
    hasher.update(b"deepai-code saved secret v1");
    let key = hasher.finalize();
    let cipher = Aes256Gcm::new_from_slice(&key)?;
    let mut nonce = [0u8; 12];
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    }
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), aes_gcm::aead::Payload { msg: plaintext.as_bytes(), aad: b"" })
        .map_err(|_| anyhow!("DAS1 encrypt failed"))?;
    let (body, tag) = ct.split_at(ct.len() - 16);
    let mut out = b"DAS1".to_vec();
    out.extend_from_slice(&nonce);
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, &out)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Discover account secret files under `<accounts_dir>/*/home/userdata/secrets/`
/// plus optional legacy `~/.deepai-code/userdata/secrets/` ("default").
pub fn discover(accounts_dir: &Path, home: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(accounts_dir) {
        let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        dirs.sort();
        for d in dirs {
            let label = d.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let p = d.join("home/userdata/secrets/deepai-account.bin");
            if p.exists() {
                out.push((label, p));
            }
        }
    }
    let legacy = home.join(".deepai-code/userdata/secrets/deepai-account.bin");
    if legacy.exists() {
        out.push(("default".to_string(), legacy));
    }
    out
}

pub fn load_all(accounts_dir: &Path, home: &Path) -> Vec<Account> {
    let mut loaded = Vec::new();
    for (label, path) in discover(accounts_dir, home) {
        match load_one(&label, &path) {
            Ok(acc) => {
                eprintln!("[accounts] loaded {label} from {}", path.display());
                loaded.push(acc);
            }
            Err(e) => {
                eprintln!("[accounts] skip {label} ({}): {e:#}", path.display());
                crate::log::warn("account_load", &format!("{label} ({}): {e:#}", path.display()));
            }
        }
    }
    loaded
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes_gcm::aead::{Aead, Payload};

    fn seal(plaintext: &[u8]) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(b"deepai-code saved secret v1");
        let key = hasher.finalize();
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce = [7u8; 12];
        let ct = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext, aad: b"" }).unwrap();
        // ct = ciphertext||tag; file layout = DAS1 || nonce || tag || ciphertext
        let (body, tag) = ct.split_at(ct.len() - 16);
        let mut out = b"DAS1".to_vec();
        out.extend_from_slice(&nonce);
        out.extend_from_slice(tag);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn das1_roundtrip_layout() {
        let sealed = seal(br#"{"apiKey":"test-key-123","username":"u"}"#);
        let pt = decrypt_das1(&sealed).unwrap();
        assert!(pt.contains("test-key-123"));
    }

    #[test]
    fn write_then_load_metadata() {
        let path = std::env::temp_dir().join(format!("das1-meta-{}.bin", std::process::id()));
        write_das1(&path, r#"{"apiKey":"k-1","username":"alice","isPro":true,"connect":{"token":"dc_x","expiresAt":"2030-01-01T00:00:00Z"}}"#).unwrap();
        let acc = load_one("t", &path).unwrap();
        assert_eq!(acc.username, "alice");
        assert!(acc.is_pro);
        assert_eq!(acc.connect_expires, "2030-01-01T00:00:00Z");
        let _ = std::fs::remove_file(&path);
    }
}
