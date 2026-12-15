use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{AeadCore, Aes256Gcm, Key, Nonce};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

#[derive(Error, Debug)]
pub enum CryptoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Encryption failed: {0}")]
    EncryptionFailed(String),
    #[error("Decryption failed: authenticated tag mismatch or corrupted data")]
    DecryptionFailed,
    #[error("Ciphertext too short: expected at least 28 bytes (12-byte nonce + 16-byte tag)")]
    CiphertextTooShort,
    #[error("Invalid UTF-8 string after decryption: {0}")]
    Utf8Error(#[from] std::string::FromUtf8Error),
    #[error("Hex decode error: {0}")]
    HexError(#[from] hex::FromHexError),
}

pub struct CryptoEngine {
    cipher: Aes256Gcm,
}

impl CryptoEngine {
    /// Creates a new `CryptoEngine` with a 256-bit key.
    pub fn new_from_key(mut key_bytes: [u8; 32]) -> Self {
        let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
        let cipher = Aes256Gcm::new(key);
        key_bytes.zeroize();
        Self { cipher }
    }

    fn read_existing_key(path: &Path) -> Result<Self, CryptoError> {
        let mut last_err = None;
        for attempt in 0..10 {
            match OpenOptions::new().read(true).open(path) {
                Ok(mut file) => {
                    let mut key_bytes = Zeroizing::new([0u8; 32]);
                    match file.read_exact(key_bytes.as_mut_slice()) {
                        Ok(()) => return Ok(Self::new_from_key(*key_bytes)),
                        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && attempt < 9 => {
                            last_err = Some(e);
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(e) => return Err(CryptoError::Io(e)),
                    }
                }
                Err(e) => return Err(CryptoError::Io(e)),
            }
        }
        Err(CryptoError::Io(last_err.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Incomplete key file")
        })))
    }

    /// Loads an existing 256-bit key from `key_path` or atomically generates a new one with 0600 POSIX permissions.
    pub fn load_or_create<P: AsRef<Path>>(key_path: P) -> Result<Self, CryptoError> {
        let path = key_path.as_ref();
        match Self::read_existing_key(path) {
            Ok(engine) => return Ok(engine),
            Err(CryptoError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }

        let mut key_bytes = Zeroizing::new([0u8; 32]);
        let raw_key = Aes256Gcm::generate_key(&mut OsRng);
        key_bytes.copy_from_slice(&raw_key);

        let nonce_suffix = uuid::Uuid::new_v4();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("secret.key");
        let tmp_path = path.with_file_name(format!(
            ".{}.tmp.{}.{}",
            file_name,
            std::process::id(),
            nonce_suffix
        ));

        let create_res = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp_path)
            }
            #[cfg(not(unix))]
            {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp_path)
            }
        };

        let mut tmp_file = create_res?;
        if let Err(e) = tmp_file
            .write_all(key_bytes.as_slice())
            .and_then(|_| tmp_file.sync_all())
        {
            drop(tmp_file);
            let _ = fs::remove_file(&tmp_path);
            return Err(CryptoError::Io(e));
        }
        drop(tmp_file);

        let link_res = fs::hard_link(&tmp_path, path);
        let _ = fs::remove_file(&tmp_path);

        match link_res {
            Ok(()) => Ok(Self::new_from_key(*key_bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Self::read_existing_key(path)
            }
            Err(_) => {
                // Fallback if hard_link is unsupported on the underlying filesystem
                #[cfg(unix)]
                let direct_res = {
                    use std::os::unix::fs::OpenOptionsExt;
                    OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(path)
                };
                #[cfg(not(unix))]
                let direct_res = OpenOptions::new().write(true).create_new(true).open(path);

                match direct_res {
                    Ok(mut file) => {
                        file.write_all(key_bytes.as_slice())?;
                        file.sync_all()?;
                        Ok(Self::new_from_key(*key_bytes))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        Self::read_existing_key(path)
                    }
                    Err(e) => Err(CryptoError::Io(e)),
                }
            }
        }
    }

    /// Encrypts plaintext bytes using AES-256-GCM with a random 96-bit nonce.
    /// Returns `[12-byte Nonce | Ciphertext + 16-byte Tag]`.
    pub fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher
            .encrypt(&nonce, plaintext)
            .map_err(|e| CryptoError::EncryptionFailed(format!("{:?}", e)))?;

        let mut output = Vec::with_capacity(nonce.len() + ciphertext.len());
        output.extend_from_slice(nonce.as_slice());
        output.extend_from_slice(&ciphertext);
        Ok(output)
    }

    /// Minimum valid payload length for AES-256-GCM: 12-byte nonce + 16-byte Poly1305 authentication tag.
    pub const MIN_CIPHERTEXT_LEN: usize = 12 + 16;

    /// Decrypts a buffer structured as `[12-byte Nonce | Ciphertext + 16-byte Tag]`.
    pub fn decrypt(&self, payload: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if payload.len() < Self::MIN_CIPHERTEXT_LEN {
            return Err(CryptoError::CiphertextTooShort);
        }

        let (nonce_bytes, ciphertext) = payload.split_at(12);
        let nonce = Nonce::from_slice(nonce_bytes);

        self.cipher
            .decrypt(nonce, ciphertext)
            .map_err(|_| CryptoError::DecryptionFailed)
    }

    /// Encrypts a UTF-8 string and returns a hex-encoded string prefixed with `$ENC$`.
    pub fn encrypt_str(&self, text: &str) -> Result<String, CryptoError> {
        let encrypted_bytes = self.encrypt(text.as_bytes())?;
        Ok(format!("$ENC${}", hex::encode(encrypted_bytes)))
    }

    /// Decrypts a string produced by `encrypt_str`.
    pub fn decrypt_str(&self, encoded: &str) -> Result<String, CryptoError> {
        if let Some(hex_part) = encoded.strip_prefix("$ENC$") {
            let bytes = hex::decode(hex_part)?;
            let decrypted_bytes = self.decrypt(&bytes)?;
            Ok(String::from_utf8(decrypted_bytes)?)
        } else {
            // Unencrypted plaintext fallback
            Ok(encoded.to_string())
        }
    }

    /// Generates an ephemeral 256-bit Data Encryption Key (DEK).
    pub fn generate_dek() -> Zeroizing<[u8; 32]> {
        let mut key = Zeroizing::new([0u8; 32]);
        let raw = Aes256Gcm::generate_key(&mut OsRng);
        key.copy_from_slice(&raw);
        key
    }

    /// Encrypts plaintext bytes using an ephemeral 256-bit DEK.
    pub fn encrypt_with_dek(dek: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let key = Key::<Aes256Gcm>::from_slice(dek);
        let cipher = Aes256Gcm::new(key);
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = cipher
            .encrypt(&nonce, plaintext)
            .map_err(|e| CryptoError::EncryptionFailed(format!("{:?}", e)))?;

        let mut output = Vec::with_capacity(nonce.len() + ciphertext.len());
        output.extend_from_slice(nonce.as_slice());
        output.extend_from_slice(&ciphertext);
        Ok(output)
    }

    /// Decrypts a buffer encrypted with a specific 256-bit DEK.
    pub fn decrypt_with_dek(dek: &[u8; 32], payload: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if payload.len() < Self::MIN_CIPHERTEXT_LEN {
            return Err(CryptoError::CiphertextTooShort);
        }
        let key = Key::<Aes256Gcm>::from_slice(dek);
        let cipher = Aes256Gcm::new(key);
        let (nonce_bytes, ciphertext) = payload.split_at(12);
        let nonce = Nonce::from_slice(nonce_bytes);
        cipher
            .decrypt(nonce, ciphertext)
            .map_err(|_| CryptoError::DecryptionFailed)
    }

    /// Wraps (encrypts) an ephemeral DEK with the master key.
    pub fn wrap_dek(&self, dek: &[u8; 32]) -> Result<Vec<u8>, CryptoError> {
        self.encrypt(dek)
    }

    /// Unwraps (decrypts) a DEK using the master key.
    pub fn unwrap_dek(&self, wrapped_dek: &[u8]) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
        let bytes = self.decrypt(wrapped_dek)?;
        if bytes.len() != 32 {
            return Err(CryptoError::DecryptionFailed);
        }
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&bytes);
        crate::security::protect_sensitive_buffer(key.as_slice());
        Ok(key)
    }

    /// Encrypts an entry's textual contents using an ephemeral 256-bit DEK,
    /// and returns the wrapped DEK (encrypted with master key).
    pub fn encrypt_entry_envelope(
        &self,
        entry: &mut crate::domain::ClipboardEntry,
    ) -> Result<Vec<u8>, CryptoError> {
        let dek = Self::generate_dek();
        crate::security::protect_sensitive_buffer(dek.as_slice());

        if let Some(ref text) = entry.text_content {
            let enc = Self::encrypt_with_dek(&dek, text.as_bytes())?;
            entry.text_content = Some(format!("$ENC${}", hex::encode(enc)));
        }
        if let Some(ref html) = entry.html_content {
            let enc = Self::encrypt_with_dek(&dek, html.as_bytes())?;
            entry.html_content = Some(format!("$ENC${}", hex::encode(enc)));
        }
        let enc_prev = Self::encrypt_with_dek(&dek, entry.preview.as_bytes())?;
        entry.preview = format!("$ENC${}", hex::encode(enc_prev));

        self.wrap_dek(&dek)
    }

    /// Decrypts an entry's textual contents using the wrapped DEK.
    pub fn decrypt_entry_envelope(
        &self,
        entry: &mut crate::domain::ClipboardEntry,
        wrapped_dek: &[u8],
    ) -> Result<(), CryptoError> {
        let dek = self.unwrap_dek(wrapped_dek)?;
        if let Some(ref text) = entry.text_content {
            if let Some(hex_part) = text.strip_prefix("$ENC$") {
                if let Ok(bytes) = hex::decode(hex_part) {
                    if let Ok(dec) = Self::decrypt_with_dek(&dek, &bytes) {
                        entry.text_content = String::from_utf8(dec).ok();
                    }
                }
            }
        }
        if let Some(ref html) = entry.html_content {
            if let Some(hex_part) = html.strip_prefix("$ENC$") {
                if let Ok(bytes) = hex::decode(hex_part) {
                    if let Ok(dec) = Self::decrypt_with_dek(&dek, &bytes) {
                        entry.html_content = String::from_utf8(dec).ok();
                    }
                }
            }
        }
        if let Some(hex_part) = entry.preview.strip_prefix("$ENC$") {
            if let Ok(bytes) = hex::decode(hex_part) {
                if let Ok(dec) = Self::decrypt_with_dek(&dek, &bytes) {
                    if let Ok(s) = String::from_utf8(dec) {
                        entry.preview = s;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_concurrent_load_or_create_no_race() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key_path = dir.path().join("secret.key");

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = key_path.clone();
                std::thread::spawn(move || {
                    CryptoEngine::load_or_create(&p).expect("load_or_create")
                })
            })
            .collect();

        let engines: Vec<CryptoEngine> = handles
            .into_iter()
            .map(|h| h.join().expect("thread join"))
            .collect();

        let ct = engines[0]
            .encrypt_str("cachyos-concurrent-key-check")
            .expect("encrypt");
        for engine in &engines[1..] {
            assert_eq!(
                engine.decrypt_str(&ct).expect("decrypt"),
                "cachyos-concurrent-key-check"
            );
        }
    }
}
