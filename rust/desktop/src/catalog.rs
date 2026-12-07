//! The saved-connection catalog, stored like upstream's
//! DesktopConnectionCatalogStore: encrypted at rest with a key held in the
//! macOS Keychain (Electron's safeStorage does the same), `null` when nothing
//! is saved or secure storage is unavailable, and an unreadable file is kept
//! aside, never deleted.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "rscode Safe Storage";
#[cfg(target_os = "macos")]
const KEYCHAIN_ACCOUNT: &str = "rscode";

#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    nonce: String,
    ciphertext: String,
}

pub struct CatalogStore {
    path: PathBuf,
    key: Option<[u8; 32]>,
}

#[cfg(target_os = "macos")]
fn keychain_key() -> Option<[u8; 32]> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT).ok()?;
    let decode = |hex: &str| -> Option<[u8; 32]> {
        let bytes: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect::<Option<_>>()?;
        bytes.try_into().ok()
    };
    match entry.get_password() {
        Ok(hex) => decode(&hex),
        Err(keyring::Error::NoEntry) => {
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).ok()?;
            let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
            entry.set_password(&hex).ok()?;
            Some(key)
        }
        Err(e) => {
            tracing::warn!(%e, "keychain unavailable; saved connections are disabled");
            None
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn keychain_key() -> Option<[u8; 32]> {
    None
}

impl CatalogStore {
    pub fn open(path: PathBuf) -> Self {
        Self { path, key: keychain_key() }
    }

    #[cfg(test)]
    pub fn with_key(path: PathBuf, key: Option<[u8; 32]>) -> Self {
        Self { path, key }
    }

    fn cipher(&self) -> Option<Aes256Gcm> {
        self.key.map(|k| Aes256Gcm::new_from_slice(&k).expect("32-byte key"))
    }

    fn decrypt(&self, raw: &str) -> Option<String> {
        let doc: Document = serde_json::from_str(raw).ok()?;
        let nonce = B64.decode(doc.nonce).ok()?;
        let ciphertext = B64.decode(doc.ciphertext).ok()?;
        if doc.version != 1 || nonce.len() != 12 {
            return None;
        }
        let plain = self.cipher()?.decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref()).ok()?;
        String::from_utf8(plain).ok()
    }

    /// Moves an unreadable catalog aside so a later write cannot destroy it.
    fn keep_unreadable(&self) {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let aside = self.path.with_extension(format!("unreadable-{secs}.json"));
        if std::fs::rename(&self.path, &aside).is_ok() {
            tracing::warn!(path = %aside.display(), "kept an unreadable connection catalog aside");
        }
    }

    pub fn get(&self) -> Option<String> {
        let raw = std::fs::read_to_string(&self.path).ok()?;
        self.key?;
        let plain = self.decrypt(&raw);
        if plain.is_none() {
            self.keep_unreadable();
        }
        plain
    }

    /// `false` when secure storage is unavailable, as upstream returns.
    /// SSH onboarding claims belong to the deferred remote features: refused
    /// rather than stored without the check upstream performs.
    pub fn set(&self, catalog: &str, ssh_tunnel_claim: Option<&str>) -> std::io::Result<bool> {
        if ssh_tunnel_claim.is_some() {
            return Ok(false);
        }
        let Some(cipher) = self.cipher() else { return Ok(false) };
        if let Ok(existing) = std::fs::read_to_string(&self.path) {
            if self.decrypt(&existing).is_none() {
                self.keep_unreadable();
            }
        }
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
        let ciphertext = cipher.encrypt(Nonce::from_slice(&nonce), catalog.as_bytes()).map_err(|_| std::io::Error::other("encrypt"))?;
        let doc = Document { version: 1, nonce: B64.encode(nonce), ciphertext: B64.encode(ciphertext) };
        write_private(&self.path, serde_json::to_string(&doc)?.as_bytes())?;
        Ok(true)
    }
}

/// Write-then-rename with owner-only permissions.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rscode-catalog-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn round_trips_encrypted_and_nothing_saved_is_null() {
        let d = dir("roundtrip");
        let store = CatalogStore::with_key(d.join("c.json"), Some([7; 32]));
        assert_eq!(store.get(), None);
        assert!(store.set(r#"{"version":1,"connections":[]}"#, None).unwrap());
        assert_eq!(store.get().as_deref(), Some(r#"{"version":1,"connections":[]}"#));
        let on_disk = std::fs::read_to_string(d.join("c.json")).unwrap();
        assert!(!on_disk.contains("connections"), "plaintext must not reach the disk");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(d.join("c.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn unavailable_secure_storage_behaves_like_upstream() {
        let d = dir("nokey");
        let store = CatalogStore::with_key(d.join("c.json"), None);
        assert!(!store.set("{}", None).unwrap());
        assert_eq!(store.get(), None);
    }

    #[test]
    fn unreadable_catalog_is_kept_aside_not_destroyed() {
        let d = dir("unreadable");
        let path = d.join("c.json");
        CatalogStore::with_key(path.clone(), Some([1; 32])).set("secret", None).unwrap();
        let other_key = CatalogStore::with_key(path.clone(), Some([2; 32]));
        assert_eq!(other_key.get(), None);
        let kept: Vec<_> = std::fs::read_dir(&d).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().contains("unreadable")).collect();
        assert_eq!(kept.len(), 1, "the old file is preserved");
        assert!(other_key.set("fresh", None).unwrap());
        assert_eq!(other_key.get().as_deref(), Some("fresh"));
    }

    #[test]
    fn ssh_onboarding_claims_are_refused_while_remote_is_deferred() {
        let d = dir("claim");
        let store = CatalogStore::with_key(d.join("c.json"), Some([3; 32]));
        assert!(!store.set("{}", Some("claim")).unwrap());
        assert_eq!(store.get(), None);
    }
}
