//! Credential vault providing authenticated AES-256-GCM encryption with OS keyring
//! master key management, domain-separated AAD context binding, memory zeroization,
//! and backwards-compatible legacy v1 decryption.

use aes_gcm::{
    aead::{Aead, Payload},
    Aes256Gcm, KeyInit, Nonce,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use rand::{rngs::OsRng, RngCore};
use std::fmt;
use std::sync::Mutex;
use zeroize::Zeroizing;

pub const VAULT_KEYRING_SERVICE: &str = "com.airlock.app";
pub const VAULT_KEYRING_ACCOUNT: &str = "vault_master_key_v2";

const V2_VERSION: &str = "v2";
const V2_ALGORITHM: &str = "aes-256-gcm";
const AAD_PREFIX: &str = "airlock-vault-v2|";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const GCM_TAG_LEN: usize = 16;

static KEYRING_INIT_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultError {
    KeyringUnavailable(String),
    InvalidKey(String),
    InvalidBlob(String),
    EncryptionFailed(String),
    DecryptionFailed(String),
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VaultError::KeyringUnavailable(msg) => write!(f, "Keyring unavailable: {}", msg),
            VaultError::InvalidKey(msg) => write!(f, "Invalid key: {}", msg),
            VaultError::InvalidBlob(msg) => write!(f, "Invalid ciphertext blob: {}", msg),
            VaultError::EncryptionFailed(msg) => write!(f, "Encryption failed: {}", msg),
            VaultError::DecryptionFailed(msg) => write!(f, "Decryption failed: {}", msg),
        }
    }
}

impl std::error::Error for VaultError {}

/// Source of the 256-bit vault master key.
pub trait KeyProvider: Send + Sync {
    fn key(&self) -> Result<Zeroizing<[u8; 32]>, VaultError>;
}

/// Master key provider backed by the operating system keyring.
///
/// On first use, generates 32 cryptographically random bytes, stores them
/// base64-encoded under service `"com.airlock.app"` and account `"vault_master_key_v2"`,
/// and returns them wrapped in [`Zeroizing`].
#[derive(Debug, Clone)]
pub struct KeyringKeyProvider {
    service: String,
    account: String,
}

impl KeyringKeyProvider {
    pub fn new() -> Self {
        Self {
            service: VAULT_KEYRING_SERVICE.to_string(),
            account: VAULT_KEYRING_ACCOUNT.to_string(),
        }
    }

    pub fn with_entry(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            account: account.into(),
        }
    }

    fn keyring_unavailable(err: impl fmt::Display) -> VaultError {
        VaultError::KeyringUnavailable(format!(
            "Failed to access OS keyring ({}). On Linux, ensure a Secret Service daemon (such as gnome-keyring) is running and unlocked.",
            err
        ))
    }

    /// Removes the backing credential entry from the OS keyring if present.
    pub fn delete_entry(&self) -> Result<(), VaultError> {
        let entry =
            keyring::Entry::new(&self.service, &self.account).map_err(Self::keyring_unavailable)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(Self::keyring_unavailable(e)),
        }
    }
}

impl Default for KeyringKeyProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyProvider for KeyringKeyProvider {
    fn key(&self) -> Result<Zeroizing<[u8; 32]>, VaultError> {
        // Serialize first-time key creation across threads so concurrent callers
        // do not generate and overwrite distinct master keys.
        let _guard = KEYRING_INIT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let entry =
            keyring::Entry::new(&self.service, &self.account).map_err(Self::keyring_unavailable)?;

        match entry.get_password() {
            Ok(encoded) => {
                let encoded = Zeroizing::new(encoded);
                let decoded = Zeroizing::new(STANDARD.decode(encoded.trim()).map_err(|_| {
                    VaultError::InvalidKey("Malformed key encoding in OS keyring".to_string())
                })?);
                if decoded.len() != KEY_LEN {
                    return Err(VaultError::InvalidKey(format!(
                        "Expected {}-byte master key in OS keyring, found {} bytes",
                        KEY_LEN,
                        decoded.len()
                    )));
                }
                let mut key = Zeroizing::new([0u8; KEY_LEN]);
                key.copy_from_slice(&decoded);
                Ok(key)
            }
            Err(keyring::Error::NoEntry) => {
                let mut key = Zeroizing::new([0u8; KEY_LEN]);
                OsRng.fill_bytes(&mut *key);
                let encoded = Zeroizing::new(STANDARD.encode(&*key));
                entry
                    .set_password(&encoded)
                    .map_err(Self::keyring_unavailable)?;
                Ok(key)
            }
            Err(e) => Err(Self::keyring_unavailable(e)),
        }
    }
}

/// In-memory key provider for unit tests that generates or wraps a key without
/// touching the OS keyring and returns the same key across repeated calls.
pub struct MockKeyProvider {
    key: Mutex<Option<Zeroizing<[u8; 32]>>>,
}

impl MockKeyProvider {
    pub fn new() -> Self {
        Self {
            key: Mutex::new(None),
        }
    }

    pub fn with_key(key: [u8; 32]) -> Self {
        Self {
            key: Mutex::new(Some(Zeroizing::new(key))),
        }
    }
}

impl Default for MockKeyProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyProvider for MockKeyProvider {
    fn key(&self) -> Result<Zeroizing<[u8; 32]>, VaultError> {
        let mut guard = self
            .key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Ok(Zeroizing::new(**existing));
        }
        let mut generated = Zeroizing::new([0u8; KEY_LEN]);
        OsRng.fill_bytes(&mut *generated);
        *guard = Some(Zeroizing::new(*generated));
        Ok(generated)
    }
}

fn build_aad(context: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(AAD_PREFIX.len() + context.len());
    aad.extend_from_slice(AAD_PREFIX.as_bytes());
    aad.extend_from_slice(context.as_bytes());
    aad
}

/// Encrypts `plaintext` with AES-256-GCM using a fresh random 12-byte nonce and
/// AAD `"airlock-vault-v2|<context>"`.
///
/// Returns `"v2$aes-256-gcm$<base64 nonce>$<base64 ciphertext+tag>"`.
pub fn encrypt(key: &[u8; 32], context: &str, plaintext: &[u8]) -> Result<String, VaultError> {
    let cipher = Aes256Gcm::new(key.into());
    let mut nonce_bytes = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let aad = build_aad(context);

    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| VaultError::EncryptionFailed("AES-256-GCM encryption error".to_string()))?;

    Ok(format!(
        "{}${}${}${}",
        V2_VERSION,
        V2_ALGORITHM,
        STANDARD.encode(nonce_bytes),
        STANDARD.encode(&ciphertext)
    ))
}

/// Decrypts a v2 vault blob encrypted by [`encrypt`], verifying the version,
/// algorithm, 12-byte nonce, authentication tag, and `"airlock-vault-v2|<context>"` AAD.
pub fn decrypt(
    key: &[u8; 32],
    context: &str,
    blob: &str,
) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    let parts: Vec<&str> = blob.split('$').collect();
    if parts.len() != 4 {
        return Err(VaultError::InvalidBlob(
            "Expected 4 '$'-delimited segments in v2 vault blob".to_string(),
        ));
    }

    if parts[0] != V2_VERSION {
        return Err(VaultError::InvalidBlob(format!(
            "Unsupported vault blob version: '{}'",
            parts[0]
        )));
    }

    if parts[1] != V2_ALGORITHM {
        return Err(VaultError::InvalidBlob(format!(
            "Unsupported vault algorithm: '{}'",
            parts[1]
        )));
    }

    if parts[2].is_empty() || parts[3].is_empty() {
        return Err(VaultError::InvalidBlob(
            "Empty nonce or ciphertext segment in v2 vault blob".to_string(),
        ));
    }

    let nonce_bytes = STANDARD
        .decode(parts[2])
        .map_err(|_| VaultError::InvalidBlob("Invalid base64 nonce".to_string()))?;
    if nonce_bytes.len() != NONCE_LEN {
        return Err(VaultError::InvalidBlob(format!(
            "Invalid nonce length: expected {} bytes, got {}",
            NONCE_LEN,
            nonce_bytes.len()
        )));
    }

    let ct_bytes = STANDARD
        .decode(parts[3])
        .map_err(|_| VaultError::InvalidBlob("Invalid base64 ciphertext".to_string()))?;
    if ct_bytes.len() < GCM_TAG_LEN {
        return Err(VaultError::InvalidBlob(
            "Ciphertext shorter than 16-byte GCM authentication tag".to_string(),
        ));
    }

    let cipher = Aes256Gcm::new(key.into());
    let nonce = Nonce::from_slice(&nonce_bytes);
    let aad = build_aad(context);

    let plaintext = cipher
        .decrypt(
            nonce,
            Payload {
                msg: &ct_bytes,
                aad: &aad,
            },
        )
        .map_err(|_| {
            VaultError::DecryptionFailed(
                "AES-256-GCM authentication or decryption failed".to_string(),
            )
        })?;

    Ok(Zeroizing::new(plaintext))
}

/// Decrypts a legacy v1 ciphertext produced by `utils/security.ts`.
///
/// Legacy format: `<base64 12-byte IV>:<base64 ciphertext+tag>` using Web Crypto
/// AES-256-GCM with no AAD and a raw 32-byte key.
pub fn decrypt_legacy_v1(
    raw_key_bytes: &[u8],
    blob: &str,
) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    if raw_key_bytes.len() != KEY_LEN {
        return Err(VaultError::InvalidKey(format!(
            "Legacy key must be {} bytes, got {}",
            KEY_LEN,
            raw_key_bytes.len()
        )));
    }

    let parts: Vec<&str> = blob.split(':').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err(VaultError::InvalidBlob(
            "Expected '<base64 iv>:<base64 ciphertext>' in legacy v1 blob".to_string(),
        ));
    }

    let iv_bytes = STANDARD
        .decode(parts[0])
        .map_err(|_| VaultError::InvalidBlob("Invalid base64 IV in legacy v1 blob".to_string()))?;
    if iv_bytes.len() != NONCE_LEN {
        return Err(VaultError::InvalidBlob(format!(
            "Invalid IV length in legacy v1 blob: expected {} bytes, got {}",
            NONCE_LEN,
            iv_bytes.len()
        )));
    }

    let ct_bytes = STANDARD.decode(parts[1]).map_err(|_| {
        VaultError::InvalidBlob("Invalid base64 ciphertext in legacy v1 blob".to_string())
    })?;
    if ct_bytes.len() < GCM_TAG_LEN {
        return Err(VaultError::InvalidBlob(
            "Legacy ciphertext shorter than 16-byte GCM tag".to_string(),
        ));
    }

    let cipher = Aes256Gcm::new_from_slice(raw_key_bytes)
        .map_err(|_| VaultError::InvalidKey("Invalid AES-256 key bytes".to_string()))?;
    let nonce = Nonce::from_slice(&iv_bytes);

    let plaintext = cipher
        .decrypt(nonce, ct_bytes.as_ref())
        .map_err(|_| VaultError::DecryptionFailed("Legacy v1 decryption failed".to_string()))?;

    Ok(Zeroizing::new(plaintext))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_round_trip() {
        let provider = MockKeyProvider::new();
        let key = provider.key().unwrap();
        let ctx = "host:h1:password";

        for payload in [
            b"super-secret-password".as_slice(),
            b"".as_slice(),
            b"\x00\x01\xff\xfeutf8-\xf0\x9f\x94\x92".as_slice(),
        ] {
            let blob = encrypt(&key, ctx, payload).unwrap();
            let parts: Vec<&str> = blob.split('$').collect();
            assert_eq!(parts.len(), 4);
            assert_eq!(parts[0], "v2");
            assert_eq!(parts[1], "aes-256-gcm");
            assert_eq!(STANDARD.decode(parts[2]).unwrap().len(), 12);

            let recovered = decrypt(&key, ctx, &blob).unwrap();
            assert_eq!(recovered.as_slice(), payload);
        }
    }

    #[test]
    fn test_wrong_key_fails() {
        let k1 = MockKeyProvider::new().key().unwrap();
        let k2 = MockKeyProvider::new().key().unwrap();
        assert_ne!(&*k1, &*k2);

        let blob = encrypt(&k1, "host:h1:password", b"secret").unwrap();
        let err = decrypt(&k2, "host:h1:password", &blob).unwrap_err();
        assert!(matches!(err, VaultError::DecryptionFailed(_)));
    }

    #[test]
    fn test_tampered_ciphertext_fails() {
        let key = MockKeyProvider::new().key().unwrap();
        let ctx = "host:h1:password";
        let blob = encrypt(&key, ctx, b"my-ssh-password").unwrap();

        let mut parts: Vec<String> = blob.split('$').map(str::to_string).collect();
        let mut ct_bytes = STANDARD.decode(&parts[3]).unwrap();
        ct_bytes[0] ^= 0x01;
        parts[3] = STANDARD.encode(&ct_bytes);
        let tampered_ct = parts.join("$");

        assert!(matches!(
            decrypt(&key, ctx, &tampered_ct),
            Err(VaultError::DecryptionFailed(_))
        ));

        // Tampering with the nonce also fails authentication.
        let mut parts_nonce: Vec<String> = blob.split('$').map(str::to_string).collect();
        let mut nonce_bytes = STANDARD.decode(&parts_nonce[2]).unwrap();
        nonce_bytes[11] ^= 0x80;
        parts_nonce[2] = STANDARD.encode(&nonce_bytes);
        let tampered_nonce = parts_nonce.join("$");

        assert!(matches!(
            decrypt(&key, ctx, &tampered_nonce),
            Err(VaultError::DecryptionFailed(_))
        ));
    }

    #[test]
    fn test_wrong_context_aad_fails() {
        let key = MockKeyProvider::new().key().unwrap();
        let blob = encrypt(&key, "host:host-a:password", b"hunter2").unwrap();

        // Moving blob to another field or host must fail due to AAD mismatch.
        assert!(matches!(
            decrypt(&key, "host:host-b:password", &blob),
            Err(VaultError::DecryptionFailed(_))
        ));
        assert!(matches!(
            decrypt(&key, "host:host-a:passphrase", &blob),
            Err(VaultError::DecryptionFailed(_))
        ));
        assert!(matches!(
            decrypt(&key, "", &blob),
            Err(VaultError::DecryptionFailed(_))
        ));
    }

    #[test]
    fn test_1000_encryptions_distinct_nonces() {
        let key = MockKeyProvider::new().key().unwrap();
        let ctx = "host:nonce-test:password";
        let mut nonces = HashSet::with_capacity(1000);
        let mut blobs = HashSet::with_capacity(1000);

        for _ in 0..1000 {
            let blob = encrypt(&key, ctx, b"identical-plaintext").unwrap();
            let parts: Vec<&str> = blob.split('$').collect();
            assert_eq!(parts.len(), 4);
            nonces.insert(parts[2].to_string());
            blobs.insert(blob);
        }

        assert_eq!(nonces.len(), 1000, "all 1000 nonces must be distinct");
        assert_eq!(blobs.len(), 1000, "all 1000 ciphertexts must be distinct");
    }

    #[test]
    fn test_v2_parse_errors_for_malformed_blobs() {
        let key = MockKeyProvider::new().key().unwrap();
        let ctx = "host:parse-test:password";
        let valid_nonce = STANDARD.encode([1u8; 12]);
        let valid_ct = STANDARD.encode([2u8; 24]);

        let malformed_cases = [
            "",
            "not-a-blob",
            "DMGf0r8tdWRrzCi3:Wd0UggjD1DktvDANwRshn72g75Qt5t9jQtRx9LtaSr1AZL621+tj",
            &format!("v2$aes-256-gcm${}", valid_nonce),
            &format!("v2$aes-256-gcm${}${}$extra", valid_nonce, valid_ct),
            &format!("v1$aes-256-gcm${}${}", valid_nonce, valid_ct),
            &format!("v3$aes-256-gcm${}${}", valid_nonce, valid_ct),
            &format!("v2$chacha20-poly1305${}${}", valid_nonce, valid_ct),
            &format!("v2$aes-256-gcm$${}", valid_ct),
            &format!("v2$aes-256-gcm${}$", valid_nonce),
            &format!("v2$aes-256-gcm$!!!not_base64!!!${}", valid_ct),
            &format!("v2$aes-256-gcm${}$!!!not_base64!!!", valid_nonce),
            &format!("v2$aes-256-gcm${}${}", STANDARD.encode([0u8; 11]), valid_ct),
            &format!("v2$aes-256-gcm${}${}", STANDARD.encode([0u8; 13]), valid_ct),
            &format!(
                "v2$aes-256-gcm${}${}",
                valid_nonce,
                STANDARD.encode([0u8; 15])
            ),
        ];

        for bad in malformed_cases {
            let err = decrypt(&key, ctx, bad).unwrap_err();
            assert!(
                matches!(err, VaultError::InvalidBlob(_)),
                "expected InvalidBlob for {:?}, got {:?}",
                bad,
                err
            );
        }
    }

    #[test]
    fn test_legacy_v1_known_answer() {
        // Known-answer vector generated with Node's crypto.webcrypto.subtle using
        // the exact algorithm and encoding from utils/security.ts:
        // AES-GCM 256-bit raw key, 12-byte random IV, no AAD, `${ivBase64}:${ctBase64}`.
        let raw_key_b64 = "ja+HvtEpPrgeFDrU+o6D6zWdjKJxExea0zXlhyrDSDg=";
        let legacy_blob = "DMGf0r8tdWRrzCi3:Wd0UggjD1DktvDANwRshn72g75Qt5t9jQtRx9LtaSr1AZL621+tj";

        let raw_key = STANDARD.decode(raw_key_b64).unwrap();
        let decrypted = decrypt_legacy_v1(&raw_key, legacy_blob).unwrap();
        assert_eq!(decrypted.as_slice(), b"s3cr3t-ssh-p@ssw0rd-!@#");

        // Wrong key length fails with InvalidKey
        assert!(matches!(
            decrypt_legacy_v1(&[0u8; 16], legacy_blob),
            Err(VaultError::InvalidKey(_))
        ));

        // Malformed legacy blob fails with InvalidBlob
        assert!(matches!(
            decrypt_legacy_v1(&raw_key, "missing-colon"),
            Err(VaultError::InvalidBlob(_))
        ));

        // Tampered legacy blob fails with DecryptionFailed
        let wrong_key = [0x42u8; 32];
        assert!(matches!(
            decrypt_legacy_v1(&wrong_key, legacy_blob),
            Err(VaultError::DecryptionFailed(_))
        ));
    }

    #[test]
    fn test_mock_key_provider_is_stable_across_calls() {
        let provider = MockKeyProvider::new();
        let first = provider.key().unwrap();
        let second = provider.key().unwrap();
        let third = provider.key().unwrap();

        assert_eq!(&*first, &*second);
        assert_eq!(&*second, &*third);
        assert_ne!(&*first, &[0u8; 32]);

        let other = MockKeyProvider::new();
        assert_ne!(&*first, &*other.key().unwrap());

        let fixed = [0xABu8; 32];
        let fixed_provider = MockKeyProvider::with_key(fixed);
        assert_eq!(&*fixed_provider.key().unwrap(), &fixed);
    }

    #[test]
    #[ignore]
    fn test_keyring_key_provider_round_trip() {
        let provider = KeyringKeyProvider::new();
        // Ensure a clean start
        provider.delete_entry().unwrap();

        let key1 = provider
            .key()
            .expect("first key() should create keyring entry");
        let key2 = provider
            .key()
            .expect("second key() should read existing entry");
        assert_eq!(
            &*key1, &*key2,
            "keyring key provider must persist and return the same 32-byte key"
        );

        let ctx = "host:keyring-test:password";
        let secret = b"keyring-protected-secret";
        let blob = encrypt(&key1, ctx, secret).unwrap();
        let decrypted = decrypt(&key2, ctx, &blob).unwrap();
        assert_eq!(decrypted.as_slice(), secret);

        // Clean up the created OS credential entry
        provider
            .delete_entry()
            .expect("delete_entry should remove the created keyring entry");
    }
}
