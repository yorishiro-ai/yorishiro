//! Encryption at rest for credential secrets, so a later `SigV4` check can
//! recompute a signature from the stored secret.
//!
//! The master key comes from the deployment's settings and is installed once at
//! boot. Without it no secret is stored, and decryption fails.

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::Engine;
use uuid::Uuid;

use crate::error::YorishiroError;

const NONCE_LEN: usize = 12;

static KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();

/// Installs the base64 32-byte master key once at boot.
pub(crate) fn install(encoded: &str) -> Result<(), YorishiroError> {
    let key = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|_| invalid_key())?;
    let key: [u8; 32] = key.try_into().map_err(|_| invalid_key())?;
    // One process installs the key once; every app instance booted afterwards
    // with the same deployment settings confirms it rather than failing.
    match KEY.set(key) {
        Ok(()) => Ok(()),
        Err(_) if KEY.get() == Some(&key) => Ok(()),
        Err(_) => Err(invalid_key()),
    }
}

/// Splits issued credential text into its public id and secret.
/// Session tokens join the parts with `_`, long-term keys with `:`.
pub(crate) fn split(raw: &str) -> Option<(&str, &str)> {
    raw.rsplit_once(['_', ':'])
}

/// Encrypts a secret with a fresh nonce, or returns `None` when no master key is installed.
pub(crate) fn encrypt(plaintext: &str) -> Result<Option<Vec<u8>>, YorishiroError> {
    let Some(key) = KEY.get() else {
        return Ok(None);
    };
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| invalid_key())?;
    // A random UUID gives a fresh nonce without another random source.
    let uuid = Uuid::new_v4();
    let nonce = Nonce::try_from(&uuid.as_bytes()[..NONCE_LEN]).map_err(|_| invalid_key())?;
    let sealed = cipher
        .encrypt(&nonce, plaintext.as_bytes())
        .map_err(|_| YorishiroError::Internal("credential secret encryption failed".into()))?;
    let mut ciphertext = nonce.to_vec();
    ciphertext.extend(sealed);
    Ok(Some(ciphertext))
}

/// Decrypts a secret produced by [`encrypt`].
pub(crate) fn decrypt(ciphertext: &[u8]) -> Result<String, YorishiroError> {
    let key = KEY.get().ok_or_else(|| {
        YorishiroError::Internal("the credential master key is not configured".into())
    })?;
    let (nonce, sealed) = ciphertext
        .split_at_checked(NONCE_LEN)
        .ok_or_else(invalid_ciphertext)?;
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| invalid_key())?;
    let nonce = Nonce::try_from(nonce).map_err(|_| invalid_ciphertext())?;
    let plaintext = cipher
        .decrypt(&nonce, sealed)
        .map_err(|_| invalid_ciphertext())?;
    String::from_utf8(plaintext).map_err(|_| invalid_ciphertext())
}

fn invalid_key() -> YorishiroError {
    YorishiroError::Internal(
        "credentials.secret_key must be a base64 32-byte key"
            .to_string()
            .into(),
    )
}

fn invalid_ciphertext() -> YorishiroError {
    YorishiroError::Internal("stored credential secret is unreadable".to_string().into())
}
