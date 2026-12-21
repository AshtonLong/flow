//! The Windows system cipher: DPAPI for the current user, plus the values the
//! Electron build's `safeStorage` wrote.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

use super::{SecretCipher, SecretError};

/// Tag on values Electron's `safeStorage` (Chromium `OSCrypt`) encrypted: a
/// 12-byte nonce and the AES-256-GCM ciphertext with its 16-byte tag follow it.
const SAFE_STORAGE_PREFIX: &[u8] = b"v10";
const SAFE_STORAGE_NONCE: usize = 12;
const SAFE_STORAGE_TAG: usize = 16;
/// Prefix of `os_crypt.encrypted_key` in `Local State` once base64-decoded.
const LOCAL_STATE_KEY_PREFIX: &[u8] = b"DPAPI";

/// The cipher the app uses: Windows DPAPI for the current user. It also reads the
/// values the Electron build wrote with `safeStorage`, whose AES key is kept,
/// DPAPI-protected, in `<user_data_dir>\Local State`.
pub fn system_cipher(user_data_dir: &Path) -> Arc<dyn SecretCipher> {
    Arc::new(SystemCipher {
        local_state: user_data_dir.join("Local State"),
        available: OnceLock::new(),
        legacy_key: OnceLock::new(),
    })
}

struct SystemCipher {
    local_state: PathBuf,
    available: OnceLock<bool>,
    legacy_key: OnceLock<Option<[u8; 32]>>,
}

impl SystemCipher {
    /// The Electron build's AES key: `CryptUnprotectData` of `os_crypt.encrypted_key`
    /// without its `DPAPI` prefix. Read once.
    fn legacy_key(&self) -> Option<&[u8; 32]> {
        self.legacy_key
            .get_or_init(|| {
                let key = read_legacy_key(&self.local_state);
                if key.is_none() {
                    log::warn!(target: "secrets", "no usable key in {}", self.local_state.display());
                }
                key
            })
            .as_ref()
    }

    fn decrypt_safe_storage(&self, data: &[u8]) -> Result<Vec<u8>, SecretError> {
        use aes_gcm::aead::Aead as _;
        use aes_gcm::{Aes256Gcm, KeyInit as _, Nonce};
        let key = self.legacy_key().ok_or_else(|| {
            SecretError::Cipher("The key the Electron build stored in Local State is unavailable.".into())
        })?;
        if data.len() < SAFE_STORAGE_NONCE + SAFE_STORAGE_TAG {
            return Err(SecretError::Cipher("The stored value is too short.".into()));
        }
        let (nonce, ciphertext) = data.split_at(SAFE_STORAGE_NONCE);
        Aes256Gcm::new(key.into())
            .decrypt(Nonce::from_slice(nonce), ciphertext)
            .map_err(|_| SecretError::Cipher("The stored value could not be decrypted.".into()))
    }
}

fn read_legacy_key(local_state: &Path) -> Option<[u8; 32]> {
    let text = fs::read_to_string(local_state).ok()?;
    let json: Value = serde_json::from_str(&text).ok()?;
    let encoded = json.get("os_crypt")?.get("encrypted_key")?.as_str()?;
    let blob = STANDARD.decode(encoded).ok()?;
    let protected = blob.strip_prefix(LOCAL_STATE_KEY_PREFIX)?;
    let key = dpapi::unprotect(protected).ok()?;
    <[u8; 32]>::try_from(key.as_slice()).ok()
}

impl SecretCipher for SystemCipher {
    fn is_available(&self) -> bool {
        *self.available.get_or_init(|| dpapi::protect(b"flow").is_ok())
    }

    /// A bare DPAPI blob: Chromium's format before "v10", which Electron's
    /// `safeStorage` still decrypts, so keys saved here survive going back to the
    /// Electron build. DPAPI blobs start with a version dword, never "v10".
    fn encrypt(&self, plain: &str) -> Result<Vec<u8>, SecretError> {
        dpapi::protect(plain.as_bytes())
    }

    fn decrypt(&self, data: &[u8]) -> Result<String, SecretError> {
        let plain = if let Some(rest) = data.strip_prefix(SAFE_STORAGE_PREFIX) {
            self.decrypt_safe_storage(rest)?
        } else {
            dpapi::unprotect(data)?
        };
        String::from_utf8(plain).map_err(|_| SecretError::Cipher("The stored value is not text.".into()))
    }
}

/// Windows DPAPI for the current user (`CryptProtectData` / `CryptUnprotectData`).
pub(crate) mod dpapi {
    use super::SecretError;
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use windows::core::w;

    fn blob_of(data: &[u8]) -> Result<CRYPT_INTEGER_BLOB, SecretError> {
        let len = u32::try_from(data.len()).map_err(|_| SecretError::Cipher("The value is too large.".into()))?;
        Ok(CRYPT_INTEGER_BLOB { cbData: len, pbData: data.as_ptr().cast_mut() })
    }

    /// Copies out and frees a blob the system allocated.
    fn take(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if blob.pbData.is_null() {
            return Vec::new();
        }
        // SAFETY: on success the API returns `cbData` readable bytes at `pbData`,
        // allocated with LocalAlloc; they are copied before being freed exactly once.
        unsafe {
            let bytes = std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec();
            LocalFree(Some(HLOCAL(blob.pbData.cast())));
            bytes
        }
    }

    pub(crate) fn protect(data: &[u8]) -> Result<Vec<u8>, SecretError> {
        let input = blob_of(data)?;
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: `input` points at `data`, which outlives the call; the API only reads it.
        unsafe { CryptProtectData(&input, w!(""), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) }
            .map_err(|error| SecretError::Cipher(format!("Encryption failed: {}", error.message())))?;
        Ok(take(output))
    }

    pub(crate) fn unprotect(data: &[u8]) -> Result<Vec<u8>, SecretError> {
        let input = blob_of(data)?;
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as above.
        unsafe { CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) }
            .map_err(|error| SecretError::Cipher(format!("Decryption failed: {}", error.message())))?;
        Ok(take(output))
    }
}

#[cfg(test)]
mod tests {
    use super::super::SecretStore;
    use super::*;

    #[test]
    fn system_cipher_round_trips_through_bare_dpapi() {
        let root = tempfile::tempdir().unwrap();
        let cipher = system_cipher(root.path());
        assert!(cipher.is_available());
        let data = cipher.encrypt("gsk_abc123 ünïcode 🔑").unwrap();
        // A DPAPI blob (version 1), readable by Electron's safeStorage too.
        assert!(data.starts_with(&[1, 0, 0, 0]));
        assert!(!data.windows(10).any(|w| w == b"gsk_abc123"));
        assert_eq!(cipher.decrypt(&data).unwrap(), "gsk_abc123 ünïcode 🔑");
        // Tampered ciphertext does not decrypt.
        let mut tampered = data.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        assert!(cipher.decrypt(&tampered).is_err());
        assert!(cipher.decrypt(b"garbage").is_err());
    }

    #[test]
    fn system_cipher_reads_a_bare_dpapi_blob() {
        let root = tempfile::tempdir().unwrap();
        let blob = dpapi::protect("older format".as_bytes()).unwrap();
        assert_eq!(system_cipher(root.path()).decrypt(&blob).unwrap(), "older format");
    }

    /// Writes `Local State` the way Chromium does: a random AES key, DPAPI-protected,
    /// prefixed with `DPAPI` and base64-encoded under `os_crypt.encrypted_key`.
    fn fake_local_state(dir: &Path, key: &[u8; 32]) {
        let mut blob = b"DPAPI".to_vec();
        blob.extend(dpapi::protect(key).unwrap());
        let state = serde_json::json!({
            "os_crypt": { "audit_enabled": true, "encrypted_key": STANDARD.encode(blob) },
            "profile": {}
        });
        fs::write(dir.join("Local State"), state.to_string()).unwrap();
    }

    /// `safeStorage.encryptString` on Windows: `v10` + nonce + AES-256-GCM(ciphertext ‖ tag).
    fn safe_storage_encrypt(key: &[u8; 32], nonce: &[u8; 12], plain: &str) -> Vec<u8> {
        use aes_gcm::aead::Aead as _;
        use aes_gcm::{Aes256Gcm, KeyInit as _, Nonce};
        let mut out = b"v10".to_vec();
        out.extend_from_slice(nonce);
        out.extend(Aes256Gcm::new(key.into()).encrypt(Nonce::from_slice(nonce), plain.as_bytes()).unwrap());
        out
    }

    #[test]
    fn system_cipher_decrypts_values_written_by_electron_safe_storage() {
        let root = tempfile::tempdir().unwrap();
        let key: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(37).wrapping_add(11));
        fake_local_state(root.path(), &key);
        let data = safe_storage_encrypt(&key, &[7; 12], "gsk_from_electron");

        let cipher = system_cipher(root.path());
        assert_eq!(cipher.decrypt(&data).unwrap(), "gsk_from_electron");

        // A value encrypted under another key fails cleanly.
        let other = safe_storage_encrypt(&[1; 32], &[7; 12], "nope");
        assert!(cipher.decrypt(&other).is_err());
        assert!(cipher.decrypt(b"v10short").is_err());
    }

    #[test]
    fn system_cipher_without_local_state_cannot_read_electron_values() {
        let root = tempfile::tempdir().unwrap();
        let data = safe_storage_encrypt(&[3; 32], &[7; 12], "gsk");
        assert!(system_cipher(root.path()).decrypt(&data).is_err());
    }

    #[test]
    fn an_electron_secrets_file_keeps_working_after_the_switch() {
        let root = tempfile::tempdir().unwrap();
        let key = [42u8; 32];
        fake_local_state(root.path(), &key);
        let file = root.path().join("secrets.bin");
        let envelope = serde_json::json!({
            "v": 1,
            "items": { "groq": STANDARD.encode(safe_storage_encrypt(&key, &[9; 12], "gsk_old")) }
        });
        fs::write(&file, envelope.to_string()).unwrap();

        let s = SecretStore::new(file.clone(), system_cipher(root.path()));
        s.load();
        assert_eq!(s.get("groq").as_deref(), Some("gsk_old"));
        s.set("openai", "sk-new").unwrap();

        let reloaded = SecretStore::new(file, system_cipher(root.path()));
        reloaded.load();
        assert_eq!(reloaded.get("groq").as_deref(), Some("gsk_old"));
        assert_eq!(reloaded.get("openai").as_deref(), Some("sk-new"));
    }
}
