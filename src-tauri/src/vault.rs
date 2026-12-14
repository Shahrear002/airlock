//! Credential vault providing authenticated AES-256-GCM encryption with OS keyring
//! master key management, domain-separated AAD context binding, memory zeroization,
//! and backwards-compatible legacy v1 decryption.

use aes_gcm::{
    aead::{Aead, Payload},
    Aes256Gcm, KeyInit, Nonce,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

pub const VAULT_KEYRING_SERVICE: &str = "com.airlock.app";
pub const VAULT_KEYRING_ACCOUNT: &str = "vault_master_key_v2";

const V2_VERSION: &str = "v2";
const V2_ALGORITHM: &str = "aes-256-gcm";
const AAD_PREFIX: &str = "airlock-vault-v2|";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const GCM_TAG_LEN: usize = 16;
const STORE_BACKUP_PREFIX: &str = "store.bin.pre-vault-";
const STORE_BACKUP_SUFFIX: &str = ".bak";
const STORE_BACKUP_RETENTION_SECS: u64 = 7 * 24 * 3600;

static KEYRING_INIT_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultError {
    KeyringUnavailable(String),
    InvalidKey(String),
    InvalidBlob(String),
    InvalidInput(String),
    EncryptionFailed(String),
    DecryptionFailed(String),
    BackupError(String),
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VaultError::KeyringUnavailable(msg) => write!(f, "Keyring unavailable: {}", msg),
            VaultError::InvalidKey(msg) => write!(f, "Invalid key: {}", msg),
            VaultError::InvalidBlob(msg) => write!(f, "Invalid ciphertext blob: {}", msg),
            VaultError::InvalidInput(msg) => write!(f, "Invalid input: {}", msg),
            VaultError::EncryptionFailed(msg) => write!(f, "Encryption failed: {}", msg),
            VaultError::DecryptionFailed(msg) => write!(f, "Decryption failed: {}", msg),
            VaultError::BackupError(msg) => write!(f, "Backup error: {}", msg),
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind")]
pub enum VaultPurpose {
    SshPassword {
        host: String,
        port: u16,
        user: String,
    },
}

impl VaultPurpose {
    /// Builds the canonical Rust-owned AAD context string from the secret's purpose.
    pub fn to_context(&self) -> String {
        match self {
            VaultPurpose::SshPassword { host, port, user } => {
                format!("ssh|{}|{}|{}", host.to_ascii_lowercase(), port, user)
            }
        }
    }
}

fn build_aad(context: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(AAD_PREFIX.len() + context.len());
    aad.extend_from_slice(AAD_PREFIX.as_bytes());
    aad.extend_from_slice(context.as_bytes());
    aad
}

/// Encrypts `plaintext` with AES-256-GCM bound to `purpose` using a fresh random
/// 12-byte nonce and AAD `"airlock-vault-v2|<purpose context>"`.
///
/// Returns `"v2$aes-256-gcm$<base64 nonce>$<base64 ciphertext+tag>"`.
pub fn encrypt_secret(
    key: &[u8; 32],
    purpose: &VaultPurpose,
    plaintext: &[u8],
) -> Result<String, VaultError> {
    let context = purpose.to_context();
    encrypt_with_context(key, &context, plaintext)
}

/// Decrypts a v2 vault blob bound to `purpose`, verifying the version, algorithm,
/// 12-byte nonce, authentication tag, and `"airlock-vault-v2|<purpose context>"` AAD.
pub fn decrypt_secret(
    key: &[u8; 32],
    purpose: &VaultPurpose,
    blob: &str,
) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    let context = purpose.to_context();
    decrypt_with_context(key, &context, blob)
}

/// Verifies that `blob` decrypts under `key` and `purpose` without exposing
/// any plaintext outside Rust.
pub fn verify_secret(key: &[u8; 32], purpose: &VaultPurpose, blob: &str) -> bool {
    decrypt_secret(key, purpose, blob).is_ok()
}

fn encrypt_with_context(
    key: &[u8; 32],
    context: &str,
    plaintext: &[u8],
) -> Result<String, VaultError> {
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

fn decrypt_with_context(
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VaultStatus {
    pub available: bool,
    pub message: String,
}

/// Checks whether the given [`KeyProvider`] can yield a master key without
/// exposing any key material in the returned status.
pub fn check_vault_status(provider: &dyn KeyProvider) -> VaultStatus {
    match provider.key() {
        Ok(_key) => VaultStatus {
            available: true,
            message: "OS keyring vault is available.".to_string(),
        },
        Err(VaultError::KeyringUnavailable(msg)) => VaultStatus {
            available: false,
            message: msg,
        },
        Err(e) => VaultStatus {
            available: false,
            message: e.to_string(),
        },
    }
}

/// Mock key provider that always returns `VaultError::KeyringUnavailable` for tests.
#[derive(Debug, Clone)]
pub struct FailingKeyProvider {
    message: String,
}

impl FailingKeyProvider {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl KeyProvider for FailingKeyProvider {
    fn key(&self) -> Result<Zeroizing<[u8; 32]>, VaultError> {
        Err(VaultError::KeyringUnavailable(self.message.clone()))
    }
}

/// Resolves an SSH password from either an explicit plaintext `password` or an
/// encrypted v2 `blob` bound to `purpose`. Rejects passing both or neither, decrypts
/// v2 blobs purely in Rust, and returns the secret wrapped in [`Zeroizing`].
pub fn resolve_password(
    plaintext: Option<String>,
    blob: Option<&str>,
    purpose: &VaultPurpose,
    key: &[u8; 32],
) -> Result<Zeroizing<String>, VaultError> {
    let plaintext = plaintext.map(Zeroizing::new);
    match (plaintext, blob) {
        (Some(_pwd), Some(_)) => Err(VaultError::InvalidInput(
            "Cannot provide both plaintext password and encrypted password blob".to_string(),
        )),
        (None, None) => Err(VaultError::InvalidInput(
            "Neither plaintext password nor encrypted password blob was provided".to_string(),
        )),
        (Some(pwd), None) => Ok(pwd),
        (None, Some(cipher_blob)) => {
            let decrypted_bytes = decrypt_secret(key, purpose, cipher_blob)?;
            let utf8 = std::str::from_utf8(&decrypted_bytes).map_err(|_| {
                VaultError::DecryptionFailed("Decrypted password is not valid UTF-8".to_string())
            })?;
            Ok(Zeroizing::new(utf8.to_owned()))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyMigrationItem {
    pub purpose: VaultPurpose,
    pub blob: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MigratedItem {
    pub purpose: VaultPurpose,
    pub blob_v2: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MigrationFailure {
    pub purpose: VaultPurpose,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MigrationReport {
    pub migrated: Vec<MigratedItem>,
    pub skipped_empty: Vec<VaultPurpose>,
    pub failed: Vec<MigrationFailure>,
}

/// Re-encrypts legacy v1 blobs under the v2 vault key from `provider`, binding each
/// entry to its [`VaultPurpose`].
///
/// Empty blobs (`""`) are recorded under `skipped_empty`. Any non-empty blob that
/// fails legacy decryption is recorded in `failed` and is never treated as empty.
/// Deletes nothing from disk or store, zeroizes all key/plaintext buffers, and
/// never includes plaintext or key material in error reasons.
pub fn migrate_legacy_items(
    provider: &dyn KeyProvider,
    legacy_key_b64: &str,
    items: Vec<LegacyMigrationItem>,
) -> Result<MigrationReport, VaultError> {
    let v2_key = provider.key()?;
    let legacy_key_b64_z = Zeroizing::new(legacy_key_b64.trim().to_string());
    let legacy_key_bytes =
        Zeroizing::new(STANDARD.decode(legacy_key_b64_z.as_str()).map_err(|_| {
            VaultError::InvalidKey("Malformed base64 encoding for legacy master key".to_string())
        })?);
    if legacy_key_bytes.len() != KEY_LEN {
        return Err(VaultError::InvalidKey(format!(
            "Legacy key must be {} bytes, got {}",
            KEY_LEN,
            legacy_key_bytes.len()
        )));
    }

    let mut report = MigrationReport::default();

    for item in items {
        if item.blob.is_empty() {
            report.skipped_empty.push(item.purpose);
            continue;
        }

        match decrypt_legacy_v1(&legacy_key_bytes, &item.blob) {
            Ok(plaintext) => match encrypt_secret(&v2_key, &item.purpose, &plaintext) {
                Ok(blob_v2) => report.migrated.push(MigratedItem {
                    purpose: item.purpose,
                    blob_v2,
                }),
                Err(e) => report.failed.push(MigrationFailure {
                    purpose: item.purpose,
                    reason: e.to_string(),
                }),
            },
            Err(e) => report.failed.push(MigrationFailure {
                purpose: item.purpose,
                reason: e.to_string(),
            }),
        }
    }

    Ok(report)
}

/// Validates that a store backup ID matches `store.bin.pre-vault-<unix timestamp>.bak`
/// strictly, containing no path separators, traversal segments, or control characters.
pub fn validate_store_backup_id(id: &str) -> Result<&str, VaultError> {
    let inner = id
        .strip_prefix(STORE_BACKUP_PREFIX)
        .and_then(|rest| rest.strip_suffix(STORE_BACKUP_SUFFIX))
        .ok_or_else(|| {
            VaultError::InvalidInput("Backup ID does not match required pattern".to_string())
        })?;
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
        return Err(VaultError::InvalidInput(
            "Backup ID timestamp segment must be non-empty ASCII digits".to_string(),
        ));
    }
    Ok(id)
}

/// Copies `store.bin` inside `app_data_dir` to `store.bin.pre-vault-<unix timestamp>.bak`
/// in the same folder (with `0600` permissions on Unix) and returns the backup ID.
pub fn backup_store_file_in(app_data_dir: &Path) -> Result<String, VaultError> {
    let store_path = app_data_dir.join("store.bin");
    let meta = std::fs::symlink_metadata(&store_path).map_err(|e| {
        VaultError::BackupError(format!("Cannot inspect store.bin for backup: {}", e))
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(VaultError::BackupError(
            "store.bin is not a regular file".to_string(),
        ));
    }

    let mut ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut backup_id = String::new();
    let mut dst_path = PathBuf::new();
    let mut dst_file: Option<std::fs::File> = None;

    for _ in 0..100 {
        let candidate_id = format!("{}{}{}", STORE_BACKUP_PREFIX, ts, STORE_BACKUP_SUFFIX);
        let candidate_path = app_data_dir.join(&candidate_id);

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        match opts.open(&candidate_path) {
            Ok(f) => {
                backup_id = candidate_id;
                dst_path = candidate_path;
                dst_file = Some(f);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                ts = ts.saturating_add(1);
            }
            Err(e) => {
                return Err(VaultError::BackupError(format!(
                    "Failed to create backup file: {}",
                    e
                )));
            }
        }
    }

    let mut dst = dst_file.ok_or_else(|| {
        VaultError::BackupError("Failed to allocate unique store backup filename".to_string())
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&dst_path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&dst_path);
            return Err(VaultError::BackupError(format!(
                "Failed to enforce 0600 permissions on backup file: {}",
                e
            )));
        }
    }

    let mut src = std::fs::File::open(&store_path)
        .map_err(|e| VaultError::BackupError(format!("Failed to open store.bin: {}", e)))?;

    if let Err(e) = io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all()) {
        drop(dst);
        let _ = std::fs::remove_file(&dst_path);
        return Err(VaultError::BackupError(format!(
            "Failed to copy store.bin to backup: {}",
            e
        )));
    }

    Ok(backup_id)
}

/// Deletes pre-vault store backups inside `app_data_dir` that are older than 7 days.
pub fn cleanup_expired_store_backups_in(app_data_dir: &Path) -> Result<usize, VaultError> {
    cleanup_expired_store_backups_with_retention(
        app_data_dir,
        Duration::from_secs(STORE_BACKUP_RETENTION_SECS),
    )
}

pub fn cleanup_expired_store_backups_with_retention(
    app_data_dir: &Path,
    retention: Duration,
) -> Result<usize, VaultError> {
    let entries = match std::fs::read_dir(app_data_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(VaultError::BackupError(format!(
                "Failed to read app data directory: {}",
                e
            )));
        }
    };

    let now = SystemTime::now();
    let mut deleted = 0usize;

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if validate_store_backup_id(name).is_err() {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if let Ok(age) = now.duration_since(modified) {
            if age > retention && std::fs::remove_file(&path).is_ok() {
                deleted += 1;
            }
        }
    }

    Ok(deleted)
}

/// Deletes a store backup file inside `app_data_dir` after strictly validating `id`
/// against the exact `store.bin.pre-vault-<unix timestamp>.bak` filename pattern.
pub fn delete_store_backup_in(app_data_dir: &Path, id: &str) -> Result<(), VaultError> {
    let valid_id = validate_store_backup_id(id)?;
    let target = app_data_dir.join(valid_id);
    if target.parent() != Some(app_data_dir) {
        return Err(VaultError::InvalidInput(
            "Backup ID escapes app data directory".to_string(),
        ));
    }

    match std::fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(VaultError::BackupError(
                    "Backup target is not a regular file".to_string(),
                ));
            }
            std::fs::remove_file(&target).map_err(|e| {
                VaultError::BackupError(format!("Failed to delete backup file: {}", e))
            })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(VaultError::BackupError(format!(
            "Failed to inspect backup file: {}",
            e
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn sample_purpose() -> VaultPurpose {
        VaultPurpose::SshPassword {
            host: "prod.example.com".to_string(),
            port: 22,
            user: "alice".to_string(),
        }
    }

    #[test]
    fn test_round_trip() {
        let provider = MockKeyProvider::new();
        let key = provider.key().unwrap();
        let purpose = sample_purpose();

        for payload in [
            b"super-secret-password".as_slice(),
            b"".as_slice(),
            b"\x00\x01\xff\xfeutf8-\xf0\x9f\x94\x92".as_slice(),
        ] {
            let blob = encrypt_secret(&key, &purpose, payload).unwrap();
            let parts: Vec<&str> = blob.split('$').collect();
            assert_eq!(parts.len(), 4);
            assert_eq!(parts[0], "v2");
            assert_eq!(parts[1], "aes-256-gcm");
            assert_eq!(STANDARD.decode(parts[2]).unwrap().len(), 12);

            let recovered = decrypt_secret(&key, &purpose, &blob).unwrap();
            assert_eq!(recovered.as_slice(), payload);
        }
    }

    #[test]
    fn test_wrong_key_fails() {
        let k1 = MockKeyProvider::new().key().unwrap();
        let k2 = MockKeyProvider::new().key().unwrap();
        assert_ne!(&*k1, &*k2);

        let purpose = sample_purpose();
        let blob = encrypt_secret(&k1, &purpose, b"secret").unwrap();
        let err = decrypt_secret(&k2, &purpose, &blob).unwrap_err();
        assert!(matches!(err, VaultError::DecryptionFailed(_)));
    }

    #[test]
    fn test_tampered_ciphertext_fails() {
        let key = MockKeyProvider::new().key().unwrap();
        let purpose = sample_purpose();
        let blob = encrypt_secret(&key, &purpose, b"my-ssh-password").unwrap();

        let mut parts: Vec<String> = blob.split('$').map(str::to_string).collect();
        let mut ct_bytes = STANDARD.decode(&parts[3]).unwrap();
        ct_bytes[0] ^= 0x01;
        parts[3] = STANDARD.encode(&ct_bytes);
        let tampered_ct = parts.join("$");

        assert!(matches!(
            decrypt_secret(&key, &purpose, &tampered_ct),
            Err(VaultError::DecryptionFailed(_))
        ));

        // Tampering with the nonce also fails authentication.
        let mut parts_nonce: Vec<String> = blob.split('$').map(str::to_string).collect();
        let mut nonce_bytes = STANDARD.decode(&parts_nonce[2]).unwrap();
        nonce_bytes[11] ^= 0x80;
        parts_nonce[2] = STANDARD.encode(&nonce_bytes);
        let tampered_nonce = parts_nonce.join("$");

        assert!(matches!(
            decrypt_secret(&key, &purpose, &tampered_nonce),
            Err(VaultError::DecryptionFailed(_))
        ));
    }

    #[test]
    fn test_purpose_binding_and_case_insensitivity() {
        let key = MockKeyProvider::new().key().unwrap();
        let p_upper = VaultPurpose::SshPassword {
            host: "Prod.Example.COM".to_string(),
            port: 22,
            user: "alice".to_string(),
        };
        let p_lower = VaultPurpose::SshPassword {
            host: "prod.example.com".to_string(),
            port: 22,
            user: "alice".to_string(),
        };
        assert_eq!(p_upper.to_context(), "ssh|prod.example.com|22|alice");
        assert_eq!(p_lower.to_context(), "ssh|prod.example.com|22|alice");

        let blob = encrypt_secret(&key, &p_upper, b"hunter2").unwrap();

        // Host case-insensitivity: upper-case host blob decrypts for lower-case host
        assert_eq!(
            decrypt_secret(&key, &p_lower, &blob).unwrap().as_slice(),
            b"hunter2"
        );

        // Moving blob to another host, port, or user must fail AAD check.
        let wrong_host = VaultPurpose::SshPassword {
            host: "staging.example.com".to_string(),
            port: 22,
            user: "alice".to_string(),
        };
        assert!(matches!(
            decrypt_secret(&key, &wrong_host, &blob),
            Err(VaultError::DecryptionFailed(_))
        ));

        let wrong_port = VaultPurpose::SshPassword {
            host: "prod.example.com".to_string(),
            port: 2222,
            user: "alice".to_string(),
        };
        assert!(matches!(
            decrypt_secret(&key, &wrong_port, &blob),
            Err(VaultError::DecryptionFailed(_))
        ));

        let wrong_user = VaultPurpose::SshPassword {
            host: "prod.example.com".to_string(),
            port: 22,
            user: "bob".to_string(),
        };
        assert!(matches!(
            decrypt_secret(&key, &wrong_user, &blob),
            Err(VaultError::DecryptionFailed(_))
        ));

        // Serde tagged format uses "kind": "SshPassword" and rejects raw context objects
        let json = serde_json::to_string(&p_lower).unwrap();
        assert!(json.contains("\"kind\":\"SshPassword\""));
        let raw_ctx_res: Result<VaultPurpose, _> =
            serde_json::from_str(r#"{"context":"ssh|prod|22|alice"}"#);
        assert!(raw_ctx_res.is_err());
    }

    #[test]
    fn test_vault_verify_true_and_false() {
        let key = MockKeyProvider::new().key().unwrap();
        let other_key = MockKeyProvider::new().key().unwrap();
        let purpose = sample_purpose();
        let blob = encrypt_secret(&key, &purpose, b"verify-secret").unwrap();

        assert!(verify_secret(&key, &purpose, &blob));
        assert!(!verify_secret(&other_key, &purpose, &blob));
        assert!(!verify_secret(
            &key,
            &VaultPurpose::SshPassword {
                host: "other.example.com".to_string(),
                port: 22,
                user: "alice".to_string(),
            },
            &blob
        ));
        assert!(!verify_secret(&key, &purpose, "corrupt-blob"));
    }

    #[test]
    fn test_1000_encryptions_distinct_nonces() {
        let key = MockKeyProvider::new().key().unwrap();
        let purpose = sample_purpose();
        let mut nonces = HashSet::with_capacity(1000);
        let mut blobs = HashSet::with_capacity(1000);

        for _ in 0..1000 {
            let blob = encrypt_secret(&key, &purpose, b"identical-plaintext").unwrap();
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
        let purpose = sample_purpose();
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
            let err = decrypt_secret(&key, &purpose, bad).unwrap_err();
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

        let purpose = VaultPurpose::SshPassword {
            host: "keyring-test.example".to_string(),
            port: 22,
            user: "tester".to_string(),
        };
        let secret = b"keyring-protected-secret";
        let blob = encrypt_secret(&key1, &purpose, secret).unwrap();
        let decrypted = decrypt_secret(&key2, &purpose, &blob).unwrap();
        assert_eq!(decrypted.as_slice(), secret);

        // Clean up the created OS credential entry
        provider
            .delete_entry()
            .expect("delete_entry should remove the created keyring entry");
    }

    #[test]
    fn test_vault_status_available_and_unavailable() {
        let mock = MockKeyProvider::new();
        let ok_status = check_vault_status(&mock);
        assert!(ok_status.available);
        assert!(!ok_status.message.is_empty());

        let failing = FailingKeyProvider::new(
            "Failed to access OS keyring (test error). On Linux, ensure a Secret Service daemon (such as gnome-keyring) is running and unlocked.",
        );
        let fail_status = check_vault_status(&failing);
        assert!(!fail_status.available);
        assert!(fail_status.message.contains("Secret Service"));
    }

    #[test]
    fn test_resolve_password_cases() {
        let key = MockKeyProvider::new().key().unwrap();
        let purpose = VaultPurpose::SshPassword {
            host: "srv-1.example.com".to_string(),
            port: 22,
            user: "deploy".to_string(),
        };
        let secret = "my-ssh-secret-!@#";
        let blob = encrypt_secret(&key, &purpose, secret.as_bytes()).unwrap();

        // 1. Blob only -> decrypted Zeroizing<String>
        let resolved_blob = resolve_password(None, Some(&blob), &purpose, &key).unwrap();
        assert_eq!(resolved_blob.as_str(), secret);

        // 2. Plaintext only -> Zeroizing<String>
        let resolved_plain =
            resolve_password(Some(secret.to_string()), None, &purpose, &key).unwrap();
        assert_eq!(resolved_plain.as_str(), secret);

        // 3. Both plaintext and blob -> error
        let err_both =
            resolve_password(Some(secret.to_string()), Some(&blob), &purpose, &key).unwrap_err();
        assert!(matches!(err_both, VaultError::InvalidInput(_)));

        // 4. Neither plaintext nor blob -> error
        let err_neither = resolve_password(None, None, &purpose, &key).unwrap_err();
        assert!(matches!(err_neither, VaultError::InvalidInput(_)));

        // 5. Wrong purpose (wrong host/port/user) -> decryption error without leaking plaintext
        let wrong_purpose = VaultPurpose::SshPassword {
            host: "srv-2.example.com".to_string(),
            port: 22,
            user: "deploy".to_string(),
        };
        let err_wrong_ctx = resolve_password(None, Some(&blob), &wrong_purpose, &key).unwrap_err();
        assert!(matches!(err_wrong_ctx, VaultError::DecryptionFailed(_)));
        assert!(!err_wrong_ctx.to_string().contains(secret));
    }

    #[test]
    fn test_vault_migrate_legacy_engine() {
        let provider = MockKeyProvider::new();
        let v2_key = provider.key().unwrap();

        // Known-answer legacy v1 vector from utils/security.ts / Node WebCrypto
        let legacy_key_b64 = "ja+HvtEpPrgeFDrU+o6D6zWdjKJxExea0zXlhyrDSDg=";
        let legacy_blob = "DMGf0r8tdWRrzCi3:Wd0UggjD1DktvDANwRshn72g75Qt5t9jQtRx9LtaSr1AZL621+tj";

        let p1 = VaultPurpose::SshPassword {
            host: "H1.Example.COM".to_string(),
            port: 22,
            user: "alice".to_string(),
        };
        let p2 = VaultPurpose::SshPassword {
            host: "h2.example.com".to_string(),
            port: 22,
            user: "bob".to_string(),
        };
        let p3 = VaultPurpose::SshPassword {
            host: "v1.example.com".to_string(),
            port: 2222,
            user: "carol".to_string(),
        };
        let p4 = VaultPurpose::SshPassword {
            host: "h3.example.com".to_string(),
            port: 22,
            user: "dave".to_string(),
        };

        let items = vec![
            LegacyMigrationItem {
                purpose: p1.clone(),
                blob: legacy_blob.to_string(),
            },
            LegacyMigrationItem {
                purpose: p2.clone(),
                blob: "".to_string(),
            },
            LegacyMigrationItem {
                purpose: p3.clone(),
                blob: "not-a-valid-legacy-blob".to_string(),
            },
            LegacyMigrationItem {
                purpose: p4.clone(),
                blob: "DMGf0r8tdWRrzCi3:AAAAAAAAAAAAAAAAAAAAAA==".to_string(),
            },
        ];

        let report = migrate_legacy_items(&provider, legacy_key_b64, items.clone()).unwrap();

        assert_eq!(report.migrated.len(), 1);
        assert_eq!(report.migrated[0].purpose, p1);
        let decrypted_v2 = decrypt_secret(&v2_key, &p1, &report.migrated[0].blob_v2).unwrap();
        assert_eq!(decrypted_v2.as_slice(), b"s3cr3t-ssh-p@ssw0rd-!@#");
        assert!(verify_secret(&v2_key, &p1, &report.migrated[0].blob_v2));

        assert_eq!(report.skipped_empty, vec![p2.clone()]);

        assert_eq!(report.failed.len(), 2);
        assert_eq!(report.failed[0].purpose, p3);
        assert_eq!(report.failed[1].purpose, p4);
        for failure in &report.failed {
            assert!(!failure.reason.contains("s3cr3t"));
            assert!(!failure.reason.contains(legacy_key_b64));
        }

        // Wrong legacy key (valid 32-byte key, wrong material): empty is still skipped_empty,
        // valid legacy blob fails decryption and is NEVER treated as empty.
        let wrong_key_b64 = STANDARD.encode([0x55u8; 32]);
        let wrong_report = migrate_legacy_items(&provider, &wrong_key_b64, items).unwrap();
        assert!(wrong_report.migrated.is_empty());
        assert_eq!(wrong_report.skipped_empty, vec![p2]);
        assert_eq!(wrong_report.failed.len(), 3);
        assert_eq!(wrong_report.failed[0].purpose, p1);
    }

    #[test]
    fn test_store_backup_copy_expiry_and_confinement() {
        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path();

        // Create store.bin with sample content
        let store_path = app_data.join("store.bin");
        let original_bytes = br#"{"hosts":"encrypted","airlock_master_key":"abc"}"#;
        std::fs::write(&store_path, original_bytes).unwrap();

        // 1. Copy store.bin -> store.bin.pre-vault-<ts>.bak
        let backup_id = backup_store_file_in(app_data).unwrap();
        assert!(validate_store_backup_id(&backup_id).is_ok());
        let backup_path = app_data.join(&backup_id);
        assert!(backup_path.exists());
        assert_eq!(std::fs::read(&backup_path).unwrap(), original_bytes);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "Unix backup file must be 0600");
        }

        // 2. Confinement checks: reject traversal, absolute paths, non-matching names
        let abs_example = backup_path.to_string_lossy().to_string();
        for bad_id in [
            "../x",
            "../store.bin.pre-vault-123.bak",
            "..\\store.bin.pre-vault-123.bak",
            "/etc/passwd",
            &abs_example,
            "store.bin",
            "known_hosts",
            "store.bin.pre-vault-.bak",
            "store.bin.pre-vault-12a3.bak",
        ] {
            assert!(
                delete_store_backup_in(app_data, bad_id).is_err(),
                "must refuse invalid backup id {:?}",
                bad_id
            );
        }
        assert!(store_path.exists(), "store.bin must remain untouched");

        // 3. Expiry cleanup: fresh backup survives, 8-day-old backup is deleted
        let expired_id = "store.bin.pre-vault-1000000.bak";
        let expired_path = app_data.join(expired_id);
        std::fs::write(&expired_path, b"old backup").unwrap();
        let eight_days_ago = SystemTime::now()
            .checked_sub(Duration::from_secs(8 * 24 * 3600))
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&expired_path)
            .unwrap()
            .set_modified(eight_days_ago)
            .unwrap();

        // Also create an unrelated file matching nothing (must NOT be touched)
        let known_hosts_path = app_data.join("known_hosts");
        std::fs::write(&known_hosts_path, b"example.com ssh-ed25519 AAAA").unwrap();

        let deleted_count = cleanup_expired_store_backups_in(app_data).unwrap();
        assert_eq!(deleted_count, 1);
        assert!(
            !expired_path.exists(),
            "expired 8-day backup must be removed"
        );
        assert!(backup_path.exists(), "fresh backup must be preserved");
        assert!(known_hosts_path.exists(), "known_hosts must not be touched");

        // 4. Valid backup ID deletion works
        delete_store_backup_in(app_data, &backup_id).unwrap();
        assert!(!backup_path.exists());
    }
}
