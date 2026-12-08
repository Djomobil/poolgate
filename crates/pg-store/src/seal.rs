//! Credentials at rest: XChaCha20-Poly1305, blob = nonce || ciphertext, the account id as
//! associated data so a blob only opens on the row it was sealed for.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};
use pg_core::Credentials;
use zeroize::Zeroizing;

use crate::{Error, MasterKey, Result};

const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;

fn cipher(key: &MasterKey) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(&Key::from(*key.bytes()))
}

pub(crate) fn seal(key: &MasterKey, account_id: &str, credentials: &Credentials) -> Result<Vec<u8>> {
    let plaintext = Zeroizing::new(
        serde_json::to_vec(credentials)
            .map_err(|_| Error::Corrupt(format!("credentials of account {account_id} could not be encoded")))?,
    );
    seal_bytes(key, account_id.as_bytes(), &plaintext)
        .map_err(|_| Error::Corrupt(format!("credentials of account {account_id} could not be sealed")))
}

/// Seals `plaintext` bound to `aad`: the blob only opens with the same `aad`.
pub(crate) fn seal_bytes(key: &MasterKey, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    let mut nonce = [0u8; NONCE_LEN];
    rand::fill(&mut nonce[..]);
    let sealed = cipher(key)
        .encrypt(&XNonce::from(nonce), Payload { msg: plaintext, aad })
        .map_err(|_| Error::Corrupt("a value could not be sealed".into()))?;
    let mut blob = Vec::with_capacity(NONCE_LEN + sealed.len());
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&sealed);
    Ok(blob)
}

/// Opens a blob of `seal_bytes`; `Unseal` with another key or another `aad`.
pub(crate) fn unseal_bytes(key: &MasterKey, aad: &[u8], blob: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    if blob.len() < NONCE_LEN + TAG_LEN {
        return Err(Error::Unseal);
    }
    let (nonce, sealed) = blob.split_at(NONCE_LEN);
    let nonce = XNonce::try_from(nonce).map_err(|_| Error::Unseal)?;
    Ok(Zeroizing::new(cipher(key).decrypt(&nonce, Payload { msg: sealed, aad }).map_err(|_| Error::Unseal)?))
}

pub(crate) fn unseal(key: &MasterKey, account_id: &str, blob: &[u8]) -> Result<Credentials> {
    let plaintext = unseal_bytes(key, account_id.as_bytes(), blob)?;
    // The decode error is dropped on purpose: its text can quote token material.
    serde_json::from_slice(&plaintext)
        .map_err(|_| Error::Corrupt(format!("sealed credentials of account {account_id} are not valid JSON")))
}
