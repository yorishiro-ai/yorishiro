//! Encryption at rest for credential secrets, so a later `SigV4` check can
//! recompute a signature from the stored secret.
//!
//! The master key comes from the deployment's settings and is installed once at
//! boot. Without it no secret is stored, and decryption fails.

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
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

/// Encrypts a secret with a fresh nonce, or returns `None` when no master key is installed.
pub(crate) fn encrypt(plaintext: &str) -> Result<Option<Vec<u8>>, YorishiroError> {
    let Some(key) = KEY.get() else {
        return Ok(None);
    };
    // A random UUID gives a fresh nonce without another random source.
    let uuid = Uuid::new_v4();
    let nonce = Nonce::try_assume_unique_for_key(&uuid.as_bytes()[..NONCE_LEN])
        .map_err(|_| invalid_key())?;
    let mut sealed = plaintext.as_bytes().to_vec();
    cipher(key)?
        .seal_in_place_append_tag(nonce, Aad::empty(), &mut sealed)
        .map_err(|_| YorishiroError::Internal("credential secret encryption failed".into()))?;
    let mut ciphertext = uuid.as_bytes()[..NONCE_LEN].to_vec();
    ciphertext.extend_from_slice(&sealed);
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
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| invalid_ciphertext())?;
    let mut sealed = sealed.to_vec();
    let plaintext = cipher(key)?
        .open_in_place(nonce, Aad::empty(), &mut sealed)
        .map_err(|_| invalid_ciphertext())?;
    String::from_utf8(plaintext.to_vec()).map_err(|_| invalid_ciphertext())
}

fn cipher(key: &[u8]) -> Result<LessSafeKey, YorishiroError> {
    UnboundKey::new(&AES_256_GCM, key)
        .map(LessSafeKey::new)
        .map_err(|_| invalid_key())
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
