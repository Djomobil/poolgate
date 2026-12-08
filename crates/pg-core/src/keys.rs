//! Device keys, the admin token, and the ids and codes of key requests.
//!
//! A presented device key is `<key_id>.<secret>`, both URL-path safe: it is the path
//! segment after `/d/` in the base URL a device is given. Secrets are 32 random bytes,
//! so a plain SHA-256 of the secret is what gets stored.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const KEY_ID_BYTES: usize = 5;
const SECRET_BYTES: usize = 32;
const ADMIN_PREFIX: &str = "pga_";

/// A freshly generated device key.
#[derive(Debug, Clone)]
pub struct NewSecret {
    pub key_id: String,
    /// `<key_id>.<secret>`: shown once, never stored.
    pub presented: String,
    /// Lowercase hex SHA-256 of the secret.
    pub secret_hash: String,
}

/// A new key id (10 lowercase hex characters) with a new secret.
pub fn generate() -> NewSecret {
    let mut id = [0u8; KEY_ID_BYTES];
    rand::fill(&mut id[..]);
    regenerate(&hex::encode(id))
}

/// A new secret for an existing key id.
pub fn regenerate(key_id: &str) -> NewSecret {
    let secret = random_b64(SECRET_BYTES);
    NewSecret {
        key_id: key_id.to_string(),
        presented: format!("{key_id}.{secret}"),
        secret_hash: sha256_hex(secret.as_bytes()),
    }
}

/// Splits a presented key into `(key_id, secret)`. `None` when it is not of that shape.
pub fn parse_presented(presented: &str) -> Option<(&str, &str)> {
    let (id, secret) = presented.split_once('.')?;
    let id_ok = id.len() == KEY_ID_BYTES * 2 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let secret_ok = !secret.is_empty()
        && secret.len() <= 128
        && secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    (id_ok && secret_ok).then_some((id, secret))
}

/// Constant-time check of a secret against a stored hash.
pub fn verify(secret: &str, secret_hash: &str) -> bool {
    hash_matches(secret.as_bytes(), secret_hash)
}

/// A new admin token and the hash to store: `(token, token_hash)`. The hash covers the
/// whole token, prefix included.
pub fn new_admin_token() -> (String, String) {
    let token = format!("{ADMIN_PREFIX}{}", random_b64(SECRET_BYTES));
    let hash = sha256_hex(token.as_bytes());
    (token, hash)
}

/// Constant-time check of an admin token against a stored hash.
pub fn verify_admin_token(token: &str, token_hash: &str) -> bool {
    hash_matches(token.as_bytes(), token_hash)
}

/// Whether two secrets are the same, in a time that does not depend on where they differ.
pub fn secrets_equal(a: &[u8], b: &[u8]) -> bool {
    bool::from(a.ct_eq(b))
}

/// Bytes of a key request id: 16 hex characters.
const KEY_REQUEST_ID_BYTES: usize = 8;
/// The characters of a key request code: digits and capitals without the look-alikes
/// 0, O, 1, I and L.
pub const KEY_REQUEST_CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
/// Characters of a key request code, shown as two groups of four.
const KEY_REQUEST_CODE_CHARS: usize = 8;

/// A new key request id: 16 lowercase hex characters.
pub fn new_key_request_id() -> String {
    let mut id = [0u8; KEY_REQUEST_ID_BYTES];
    rand::fill(&mut id[..]);
    hex::encode(id)
}

/// A new key request code, `XXXX-XXXX`, each character drawn uniformly from
/// `KEY_REQUEST_CODE_ALPHABET`.
pub fn new_key_request_code() -> String {
    let n = KEY_REQUEST_CODE_ALPHABET.len();
    // Bytes at or above the largest multiple of the alphabet size are drawn again, so
    // every character is equally likely.
    let limit = 256 - 256 % n;
    let mut chars = Vec::with_capacity(KEY_REQUEST_CODE_CHARS);
    let mut byte = [0u8; 1];
    while chars.len() < KEY_REQUEST_CODE_CHARS {
        rand::fill(&mut byte[..]);
        let b = usize::from(byte[0]);
        if b < limit {
            chars.push(char::from(KEY_REQUEST_CODE_ALPHABET[b % n]));
        }
    }
    let (a, b) = chars.split_at(KEY_REQUEST_CODE_CHARS / 2);
    format!("{}-{}", a.iter().collect::<String>(), b.iter().collect::<String>())
}

/// A new key request verifier: 32 random bytes, URL-safe base64, kept by the laptop.
pub fn new_key_request_verifier() -> String {
    random_b64(SECRET_BYTES)
}

/// The `verifier_hash` of a key request: lowercase hex SHA-256 of the verifier's bytes.
pub fn key_request_verifier_hash(verifier: &str) -> String {
    sha256_hex(verifier.as_bytes())
}

/// Whether `value` has the shape of a SHA-256 in lowercase hex: 64 of `[0-9a-f]`.
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn random_b64(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::fill(&mut bytes[..]);
    URL_SAFE_NO_PAD.encode(&bytes)
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn hash_matches(value: &[u8], stored_hex: &str) -> bool {
    let Ok(stored) = hex::decode(stored_hex) else { return false };
    if stored.len() != 32 {
        return false;
    }
    let actual = Sha256::digest(value);
    bool::from(actual.as_slice().ct_eq(&stored))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_key_has_the_documented_shape() {
        let k = generate();
        assert_eq!(k.key_id.len(), 10);
        assert!(k.key_id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        let (id, secret) = parse_presented(&k.presented).expect("presented key parses");
        assert_eq!(id, k.key_id);
        assert_eq!(secret.len(), 43);
        assert_eq!(k.secret_hash.len(), 64);
        assert!(verify(secret, &k.secret_hash));
        assert!(!verify("wrong", &k.secret_hash));
        assert!(!verify(secret, "not-hex"));
        assert!(!verify(secret, ""));
    }

    #[test]
    fn regenerate_keeps_id_changes_secret() {
        let a = generate();
        let b = regenerate(&a.key_id);
        assert_eq!(a.key_id, b.key_id);
        assert_ne!(a.presented, b.presented);
        assert_ne!(a.secret_hash, b.secret_hash);
    }

    #[test]
    fn known_hash() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(verify("abc", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
        assert!(verify("abc", "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"));
    }

    #[test]
    fn parse_presented_rejects_bad_shapes() {
        for bad in [
            "",
            "abc",
            "0123456789",
            "0123456789.",
            ".secret",
            "012345678.secret",
            "0123456789a.secret",
            "ABCDEF0123.secret",
            "0123456789.sec/ret",
            "0123456789.sec.ret",
            "012345678g.secret",
        ] {
            assert_eq!(parse_presented(bad), None, "{bad:?}");
        }
        assert_eq!(parse_presented("0123456789.aZ-_9"), Some(("0123456789", "aZ-_9")));
    }

    #[test]
    fn key_request_ids_and_codes() {
        let id = new_key_request_id();
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(id, new_key_request_id());
        for _ in 0..200 {
            let code = new_key_request_code();
            assert_eq!(code.len(), 9, "{code}");
            assert_eq!(code.as_bytes()[4], b'-', "{code}");
            assert!(code.bytes().filter(|&b| b != b'-').all(|b| KEY_REQUEST_CODE_ALPHABET.contains(&b)), "{code}");
        }
        for look_alike in *b"0O1IL" {
            assert!(!KEY_REQUEST_CODE_ALPHABET.contains(&look_alike));
        }
        let verifier = new_key_request_verifier();
        let hash = key_request_verifier_hash(&verifier);
        assert!(is_sha256_hex(&hash));
        assert!(verify(&verifier, &hash));
        assert_eq!(
            key_request_verifier_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(is_sha256_hex(&"ab".repeat(32)));
        assert!(!is_sha256_hex(&"AB".repeat(32)));
        assert!(!is_sha256_hex(&"a".repeat(63)));
        assert!(!is_sha256_hex(&"g".repeat(64)));
    }

    #[test]
    fn admin_token() {
        let (token, hash) = new_admin_token();
        assert!(token.starts_with("pga_"));
        assert_eq!(token.len(), 4 + 43);
        assert!(verify_admin_token(&token, &hash));
        assert!(!verify_admin_token(&token[..token.len() - 1], &hash));
        let (other, _) = new_admin_token();
        assert_ne!(token, other);
    }
}
