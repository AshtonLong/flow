//! The Linux system cipher: AES-256-GCM under a random key that lives in the
//! desktop's Secret Service (GNOME Keyring, KWallet, KeePassXC). `secrets.bin`
//! keeps its envelope and only ever holds ciphertext, as on Windows, where DPAPI
//! plays this part. Without a Secret Service nothing is saved: there is no
//! fallback to a key in a plain file.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use aes_gcm::aead::{Aead as _, OsRng};
use aes_gcm::{AeadCore as _, Aes256Gcm, KeyInit as _, Nonce};
use parking_lot::Mutex;
use secret_service::EncryptionType;
use secret_service::blocking::SecretService;

use super::{SecretCipher, SecretError};

/// Tag on values this cipher wrote; the 12-byte nonce and the ciphertext follow.
const PREFIX: &[u8] = b"fl1";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

/// How the key's item is found again in the keyring.
const ATTRIBUTES: [(&str, &str); 2] = [("application", "computer.flow.dictation"), ("purpose", "api-key-encryption")];
const LABEL: &str = "Flow API key encryption";

/// How long to wait for the keyring, which may be asking the user to unlock it.
const KEYRING_TIMEOUT: Duration = Duration::from_secs(60);

type Key = [u8; 32];

/// Where the key comes from. `create` allows making one if there is none yet.
pub(super) type KeySource = Arc<dyn Fn(bool) -> Result<Key, SecretError> + Send + Sync>;

/// The cipher the app uses. The folder is unused: the key is in the user's keyring.
pub fn system_cipher(_user_data_dir: &Path) -> Arc<dyn SecretCipher> {
    Arc::new(KeyringCipher::new(Arc::new(keyring_key)))
}

pub(super) struct KeyringCipher {
    source: KeySource,
    /// Kept once read. A failure is not: the keyring may be unlocked later.
    key: Mutex<Option<Key>>,
}

impl KeyringCipher {
    pub(super) fn new(source: KeySource) -> Self {
        Self { source, key: Mutex::new(None) }
    }

    fn key(&self, create: bool) -> Result<Key, SecretError> {
        let mut slot = self.key.lock();
        if let Some(key) = *slot {
            return Ok(key);
        }
        let key = (self.source)(create)?;
        *slot = Some(key);
        Ok(key)
    }
}

impl SecretCipher for KeyringCipher {
    fn is_available(&self) -> bool {
        match self.key(true) {
            Ok(_) => true,
            Err(error) => {
                log::warn!(target: "secrets", "the keyring is unavailable: {error}");
                false
            }
        }
    }

    fn encrypt(&self, plain: &str) -> Result<Vec<u8>, SecretError> {
        let key = self.key(true)?;
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = Aes256Gcm::new(&key.into())
            .encrypt(&nonce, plain.as_bytes())
            .map_err(|_| SecretError::Cipher("Encryption failed.".into()))?;
        Ok([PREFIX, nonce.as_slice(), &ciphertext].concat())
    }

    fn decrypt(&self, data: &[u8]) -> Result<String, SecretError> {
        let rest = data
            .strip_prefix(PREFIX)
            .ok_or_else(|| SecretError::Cipher("The stored value was not written by Flow on Linux.".into()))?;
        if rest.len() < NONCE_LEN + TAG_LEN {
            return Err(SecretError::Cipher("The stored value is too short.".into()));
        }
        let (nonce, ciphertext) = rest.split_at(NONCE_LEN);
        // A new key could not decrypt anything, so never make one here.
        let key = self.key(false)?;
        let plain = Aes256Gcm::new(&key.into())
            .decrypt(Nonce::from_slice(nonce), ciphertext)
            .map_err(|_| SecretError::Cipher("The stored value could not be decrypted.".into()))?;
        String::from_utf8(plain).map_err(|_| SecretError::Cipher("The stored value is not text.".into()))
    }
}

/// Reads the key from the Secret Service. Runs on its own thread, because the
/// blocking D-Bus client must not be used from inside the app's async runtime.
fn keyring_key(create: bool) -> Result<Key, SecretError> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().name("flow-keyring".into()).spawn(move || {
        let _ = tx.send(read_or_create(create));
    })?;
    rx.recv_timeout(KEYRING_TIMEOUT)
        .map_err(|_| SecretError::Cipher("The keyring did not answer.".into()))?
        .map_err(|error| SecretError::Cipher(format!("Keyring: {error}")))
}

fn read_or_create(create: bool) -> Result<Key, Box<dyn std::error::Error + Send + Sync>> {
    let service = SecretService::connect(EncryptionType::Dh)?;
    let attributes: HashMap<&str, &str> = ATTRIBUTES.into_iter().collect();
    let found = service.search_items(attributes.clone())?;
    if let Some(item) = found.unlocked.first().or(found.locked.first()) {
        if item.is_locked()? {
            item.unlock()?;
        }
        let secret = item.get_secret()?;
        return Key::try_from(secret.as_slice()).map_err(|_| "the stored key has the wrong length".into());
    }
    if !create {
        return Err("Flow's encryption key is missing".into());
    }
    let collection = service.get_default_collection()?;
    if collection.is_locked()? {
        collection.unlock()?;
    }
    let key: Key = Aes256Gcm::generate_key(&mut OsRng).into();
    collection.create_item(LABEL, attributes, &key, false, "application/octet-stream")?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn cipher(key: Key) -> KeyringCipher {
        KeyringCipher::new(Arc::new(move |_| Ok(key)))
    }

    #[test]
    fn round_trips_and_hides_the_value() {
        let cipher = cipher([7; 32]);
        let data = cipher.encrypt("gsk_abc123 ünïcode 🔑").unwrap();
        assert!(data.starts_with(PREFIX));
        assert!(!data.windows(10).any(|w| w == b"gsk_abc123"));
        assert_eq!(cipher.decrypt(&data).unwrap(), "gsk_abc123 ünïcode 🔑");
        // A fresh nonce each time.
        assert_ne!(cipher.encrypt("same").unwrap(), cipher.encrypt("same").unwrap());
    }

    #[test]
    fn rejects_tampered_foreign_and_short_values() {
        let good = cipher([7; 32]);
        let mut data = good.encrypt("gsk").unwrap();
        assert!(cipher([8; 32]).decrypt(&data).is_err());
        *data.last_mut().unwrap() ^= 0xff;
        assert!(good.decrypt(&data).is_err());
        assert!(good.decrypt(b"garbage").is_err());
        assert!(good.decrypt(b"fl1short").is_err());
    }

    #[test]
    fn never_creates_a_key_to_decrypt_and_retries_a_failed_keyring() {
        let unlocked = Arc::new(AtomicBool::new(false));
        let source: KeySource = {
            let unlocked = unlocked.clone();
            Arc::new(move |create| {
                assert!(!create, "decrypting must not create a key");
                if unlocked.load(Ordering::SeqCst) { Ok([7; 32]) } else { Err(SecretError::Unavailable) }
            })
        };
        let data = cipher([7; 32]).encrypt("gsk").unwrap();
        let cipher = KeyringCipher::new(source);
        assert!(cipher.decrypt(&data).is_err());
        unlocked.store(true, Ordering::SeqCst);
        assert_eq!(cipher.decrypt(&data).unwrap(), "gsk");
    }

    #[test]
    #[ignore = "uses the desktop keyring"]
    fn keeps_its_key_in_the_keyring() {
        let dir = tempfile::tempdir().unwrap();
        let data = system_cipher(dir.path()).encrypt("gsk").unwrap();
        assert_eq!(system_cipher(dir.path()).decrypt(&data).unwrap(), "gsk");
    }
}
