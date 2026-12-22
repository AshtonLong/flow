//! API keys, encrypted one by one and kept in `secrets.bin`. `config.toml` only
//! holds references such as `api_key = "secret:groq"`. The cipher is injected
//! ([`system_cipher`] in the app) so the store itself is plain file handling.
//! PORT: src/main/secrets/store.ts
//!
//! The file is the Electron build's envelope, `{"v":1,"items":{"<id>":"<base64>"}}`,
//! and [`system_cipher`] also decrypts the values Electron's `safeStorage` wrote,
//! so a user switching builds keeps their keys.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Map, Value};

use crate::fs_util::{with_suffix, write_file_atomic};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
#[path = "secrets/windows.rs"]
mod windows_cipher;

/// The cipher the app uses, chosen by OS.
#[cfg(target_os = "linux")]
pub use linux::system_cipher;
#[cfg(windows)]
pub use windows_cipher::system_cipher;

/// Encrypts and decrypts single values. Stands in for Electron's `safeStorage`.
pub trait SecretCipher: Send + Sync {
    fn is_available(&self) -> bool;
    /// `safeStorage.encryptString`
    fn encrypt(&self, plain: &str) -> Result<Vec<u8>, SecretError>;
    /// `safeStorage.decryptString`
    fn decrypt(&self, data: &[u8]) -> Result<String, SecretError>;
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("A secret needs an id.")]
    EmptyId,
    /// Refused rather than fall back to storing the key in the clear.
    #[error("Secure storage is not available on this system, so the key was not saved.")]
    Unavailable,
    #[error("{0}")]
    Cipher(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

const REF_PREFIX: &str = "secret:";

/// `"secret:groq"` → `"groq"`; anything else → `None`.
pub fn secret_ref(value: Option<&str>) -> Option<&str> {
    value?.strip_prefix(REF_PREFIX).filter(|id| !id.is_empty())
}

/// Decodes base64 the way Node's `Buffer.from(text, 'base64')` does: both
/// alphabets, padding optional, other characters skipped, stopping at `=`.
fn decode_base64_loose(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

fn parse_envelope(text: &str) -> Option<IndexMap<String, Vec<u8>>> {
    let data: Value = serde_json::from_str(text).ok()?;
    let items = match (data.get("v").and_then(Value::as_f64), data.get("items")) {
        (Some(1.0), Some(Value::Object(items))) => items,
        _ => return None, // "Unrecognised secrets file"
    };
    let mut out = IndexMap::new();
    for (id, encoded) in items {
        out.insert(id.clone(), decode_base64_loose(encoded.as_str()?));
    }
    Some(out)
}

#[derive(Default)]
struct Items {
    /// Ciphertext only: values are decrypted on demand and never cached in the clear.
    items: IndexMap<String, Vec<u8>>,
    loaded: bool,
}

/// The `secrets.bin` store. Thread-safe; writes happen one at a time.
pub struct SecretStore {
    path: PathBuf,
    cipher: Arc<dyn SecretCipher>,
    state: Mutex<Items>,
}

impl SecretStore {
    pub fn new(path: PathBuf, cipher: Arc<dyn SecretCipher>) -> Self {
        Self { path, cipher, state: Mutex::new(Items::default()) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the file. Never fails: a corrupt file is copied to `<file>.corrupt` and ignored.
    pub fn load(&self) {
        self.load_into(&mut self.state.lock());
    }

    fn load_into(&self, state: &mut Items) {
        state.loaded = true;
        let text = match fs::read(&self.path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => {
                // Missing or unreadable: start empty.
                state.items.clear();
                return;
            }
        };
        match parse_envelope(&text) {
            Some(items) => state.items = items,
            None => {
                state.items.clear();
                // Kept for recovery, since the next `set` overwrites the original.
                if let Err(error) = fs::copy(&self.path, with_suffix(&self.path, ".corrupt")) {
                    log::warn!(target: "secrets", "could not keep a copy of the unreadable secrets file: {error}");
                }
                log::warn!(target: "secrets", "secrets file is unreadable; starting empty");
            }
        }
    }

    pub fn has(&self, id: &str) -> bool {
        self.state.lock().items.contains_key(id)
    }

    /// The decrypted secret, or `None` if it is missing or cannot be decrypted. Main process only.
    pub fn get(&self, id: &str) -> Option<String> {
        let data = self.state.lock().items.get(id)?.clone();
        self.cipher.decrypt(&data).ok()
    }

    /// Stores a secret; an empty string deletes it. Fails if encryption is unavailable.
    pub fn set(&self, id: &str, value: &str) -> Result<(), SecretError> {
        if value.is_empty() {
            return self.delete(id);
        }
        if id.is_empty() {
            return Err(SecretError::EmptyId);
        }
        if !self.cipher.is_available() {
            // Refuse rather than fall back to storing the key in the clear.
            return Err(SecretError::Unavailable);
        }
        let data = self.cipher.encrypt(value)?;
        self.mutate(|items| {
            items.insert(id.to_string(), data);
            true
        })
    }

    pub fn delete(&self, id: &str) -> Result<(), SecretError> {
        self.mutate(|items| items.shift_remove(id).is_some())
    }

    pub fn ids(&self) -> Vec<String> {
        self.state.lock().items.keys().cloned().collect()
    }

    /// Applies a change and writes the file, one change at a time. `change` returns
    /// false when it changed nothing, and then nothing is written.
    fn mutate(&self, change: impl FnOnce(&mut IndexMap<String, Vec<u8>>) -> bool) -> Result<(), SecretError> {
        let mut state = self.state.lock();
        // A store that was never loaded would otherwise overwrite the secrets already on disk.
        if !state.loaded {
            self.load_into(&mut state);
        }
        if !change(&mut state.items) {
            return Ok(());
        }
        let items: Map<String, Value> =
            state.items.iter().map(|(id, data)| (id.clone(), Value::from(STANDARD.encode(data)))).collect();
        let mut envelope = Map::new();
        envelope.insert("v".into(), Value::from(1));
        envelope.insert("items".into(), Value::Object(items));
        let text = Value::Object(envelope).to_string();
        write_file_atomic(&self.path, text.as_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
