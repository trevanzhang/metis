//! Credential storage for Metis desktop.
//!
//! API keys and MCP bearer tokens are never written to `config.toml` or the
//! SQLite store. `AppConfig` only records a stable `credential_ref`; the secret
//! itself lives in the Windows Credential Manager (or an in-memory store used
//! by tests) behind the [`CredentialStore`] abstraction.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

/// Canonical credential target for the legacy/default model API key.
pub const MODEL_CREDENTIAL_REF: &str = "metis/model/api_key";

/// Maximum size of a generic credential blob accepted by Windows.
pub const MAX_SECRET_BYTES: usize = 2560;

/// Canonical credential target for a model provider's API key.
///
/// The `"default"` provider reuses [`MODEL_CREDENTIAL_REF`] so upgraded
/// single-model installations keep their existing credential entry without
/// asking the user to re-enter their API key.
pub fn model_provider_credential_ref(provider_id: &str) -> String {
    let normalized: String = provider_id
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = normalized.trim_matches('-');
    if trimmed.is_empty() || trimmed == "default" {
        MODEL_CREDENTIAL_REF.to_string()
    } else {
        format!("metis/model/{trimmed}/api_key")
    }
}

/// Canonical credential target for an MCP server bearer token.
///
/// The server name is trimmed and lower-cased so that `Magpie` and `magpie`
/// resolve to the same credential entry.
pub fn mcp_credential_ref(server: &str) -> String {
    let normalized = server.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        "metis/mcp/default/token".to_string()
    } else {
        format!("metis/mcp/{normalized}/token")
    }
}

/// Canonical credential target for one stdio environment variable secret.
/// The server name and variable name are normalized so references are stable.
pub fn mcp_env_credential_ref(server: &str, env_key: &str) -> String {
    let server_lower = server.trim().to_ascii_lowercase();
    let server_part = if server_lower.is_empty() {
        "default".to_string()
    } else {
        server_lower
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                    ch
                } else {
                    '-'
                }
            })
            .collect()
    };
    let key_part: String = env_key
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("metis/mcp/{server_part}/env/{key_part}")
}

/// Credential access errors. Messages never contain the secret value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialError {
    /// The secret is empty or exceeds the platform size limit.
    InvalidSecret(String),
    /// The credential target name is empty.
    InvalidTarget,
    /// The operating system rejected the operation.
    Backend(String),
    /// A lock protecting an in-memory store was poisoned.
    Poisoned,
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CredentialError::InvalidSecret(reason) => {
                write!(f, "invalid credential secret: {reason}")
            }
            CredentialError::InvalidTarget => write!(f, "credential target must not be empty"),
            CredentialError::Backend(reason) => write!(f, "credential backend error: {reason}"),
            CredentialError::Poisoned => write!(f, "credential store lock poisoned"),
        }
    }
}

impl std::error::Error for CredentialError {}

/// Read/write/delete secrets addressed by a canonical target name.
pub trait CredentialStore: Send + Sync {
    /// Returns `Ok(None)` when no credential exists for `target`.
    fn get(&self, target: &str) -> Result<Option<String>, CredentialError>;
    /// Creates or overwrites the secret for `target`.
    fn set(&self, target: &str, secret: &str) -> Result<(), CredentialError>;
    /// Deletes the secret for `target`; deleting a missing entry is a no-op.
    fn delete(&self, target: &str) -> Result<(), CredentialError>;
    /// Returns whether a credential exists for `target`.
    fn exists(&self, target: &str) -> Result<bool, CredentialError> {
        Ok(self.get(target)?.is_some())
    }
}

/// In-memory credential store used by tests and non-Windows builds.
///
/// Values are redacted from `Debug` output so accidental logging cannot leak
/// secrets.
#[derive(Default)]
pub struct MemoryCredentialStore {
    entries: Mutex<HashMap<String, String>>,
}

impl MemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Overwrites the entry map from an existing snapshot (test helper).
    pub fn seed(&self, target: &str, secret: &str) -> Result<(), CredentialError> {
        self.set(target, secret)
    }

    /// Number of stored entries.
    pub fn len(&self) -> usize {
        self.entries.lock().map(|m| m.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl fmt::Debug for MemoryCredentialStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.len();
        f.debug_struct("MemoryCredentialStore")
            .field("entries", &format_args!("<redacted: {count} entries>"))
            .finish()
    }
}

fn validate_target(target: &str) -> Result<(), CredentialError> {
    if target.trim().is_empty() {
        Err(CredentialError::InvalidTarget)
    } else {
        Ok(())
    }
}

fn validate_secret(secret: &str) -> Result<(), CredentialError> {
    if secret.is_empty() {
        return Err(CredentialError::InvalidSecret(
            "secret must not be empty".to_string(),
        ));
    }
    if secret.len() > MAX_SECRET_BYTES {
        return Err(CredentialError::InvalidSecret(format!(
            "secret exceeds {MAX_SECRET_BYTES} bytes"
        )));
    }
    Ok(())
}

impl CredentialStore for MemoryCredentialStore {
    fn get(&self, target: &str) -> Result<Option<String>, CredentialError> {
        validate_target(target)?;
        let entries = self.entries.lock().map_err(|_| CredentialError::Poisoned)?;
        Ok(entries.get(target).cloned())
    }

    fn set(&self, target: &str, secret: &str) -> Result<(), CredentialError> {
        validate_target(target)?;
        validate_secret(secret)?;
        let mut entries = self.entries.lock().map_err(|_| CredentialError::Poisoned)?;
        entries.insert(target.to_string(), secret.to_string());
        Ok(())
    }

    fn delete(&self, target: &str) -> Result<(), CredentialError> {
        validate_target(target)?;
        let mut entries = self.entries.lock().map_err(|_| CredentialError::Poisoned)?;
        entries.remove(target);
        Ok(())
    }
}

/// Encode a secret into the credential blob stored by Windows.
pub fn encode_secret_blob(secret: &str) -> Result<Vec<u8>, CredentialError> {
    validate_secret(secret)?;
    Ok(secret.as_bytes().to_vec())
}

/// Decode a credential blob back into a UTF-8 secret.
pub fn decode_secret_blob(blob: &[u8]) -> Result<String, CredentialError> {
    String::from_utf8(blob.to_vec())
        .map_err(|_| CredentialError::Backend("credential blob is not valid UTF-8".to_string()))
}

/// Encode a target name as a NUL-terminated UTF-16 string for the `*W` APIs.
pub fn to_utf16_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
mod windows_store {
    use super::*;
    use windows::Win32::Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
        CredDeleteW, CredFree, CredReadW, CredWriteW,
    };
    use windows::core::{HRESULT, PCWSTR, PWSTR};

    /// HRESULT for `ERROR_NOT_FOUND` (1168): `0x80070490`.
    const HRESULT_NOT_FOUND: i32 = 0x8007_0490u32 as i32;

    fn is_not_found(error: &windows::core::Error) -> bool {
        error.code() == HRESULT(HRESULT_NOT_FOUND)
    }

    fn backend_error(context: &str, error: &windows::core::Error) -> CredentialError {
        // The error message only contains the Win32 error code/description,
        // never the secret.
        CredentialError::Backend(format!("{context}: {}", error.code().0))
    }

    /// Windows Credential Manager implementation backed by generic credentials.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct WinCredentialStore;

    impl WinCredentialStore {
        pub fn new() -> Self {
            Self
        }
    }

    impl CredentialStore for WinCredentialStore {
        fn get(&self, target: &str) -> Result<Option<String>, CredentialError> {
            validate_target(target)?;
            let target_w = to_utf16_null(target);
            let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
            // SAFETY: `target_w` is a valid NUL-terminated UTF-16 buffer for the
            // duration of the call, and `credential` is a valid out pointer.
            let result = unsafe {
                CredReadW(
                    PCWSTR(target_w.as_ptr()),
                    CRED_TYPE_GENERIC,
                    None,
                    &mut credential,
                )
            };
            match result {
                Ok(()) => {}
                Err(error) if is_not_found(&error) => return Ok(None),
                Err(error) => return Err(backend_error("CredReadW failed", &error)),
            }
            if credential.is_null() {
                return Ok(None);
            }
            // SAFETY: CredReadW succeeded and returned a non-null allocation
            // that must be released with CredFree.
            let value = unsafe {
                let cred = &*credential;
                let len = cred.CredentialBlobSize as usize;
                let blob = if cred.CredentialBlob.is_null() || len == 0 {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(cred.CredentialBlob, len)
                };
                let decoded = decode_secret_blob(blob);
                CredFree(credential as *const core::ffi::c_void);
                decoded
            };
            value.map(Some)
        }

        fn set(&self, target: &str, secret: &str) -> Result<(), CredentialError> {
            validate_target(target)?;
            let mut blob = encode_secret_blob(secret)?;
            if blob.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
                return Err(CredentialError::InvalidSecret(format!(
                    "secret exceeds {CRED_MAX_CREDENTIAL_BLOB_SIZE} bytes"
                )));
            }
            let target_w = to_utf16_null(target);
            let credential = CREDENTIALW {
                Type: CRED_TYPE_GENERIC,
                TargetName: PWSTR(target_w.as_ptr() as *mut u16),
                CredentialBlobSize: blob.len() as u32,
                CredentialBlob: blob.as_mut_ptr(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                ..Default::default()
            };
            // SAFETY: all pointers inside `credential` remain valid for the
            // duration of the call; the OS copies the blob before returning.
            let result = unsafe { CredWriteW(&credential, 0) };
            // Wipe the local copy of the secret after the OS has copied it.
            blob.iter_mut().for_each(|byte| *byte = 0);
            result.map_err(|error| backend_error("CredWriteW failed", &error))
        }

        fn delete(&self, target: &str) -> Result<(), CredentialError> {
            validate_target(target)?;
            let target_w = to_utf16_null(target);
            // SAFETY: `target_w` is a valid NUL-terminated UTF-16 buffer.
            let result = unsafe { CredDeleteW(PCWSTR(target_w.as_ptr()), CRED_TYPE_GENERIC, None) };
            match result {
                Ok(()) => Ok(()),
                Err(error) if is_not_found(&error) => Ok(()),
                Err(error) => Err(backend_error("CredDeleteW failed", &error)),
            }
        }
    }
}

#[cfg(windows)]
pub use windows_store::WinCredentialStore;

/// Returns the platform default credential store.
///
/// Windows uses the native Credential Manager; other platforms fall back to an
/// in-memory store so unit tests still compile and run.
pub fn default_credential_store() -> std::sync::Arc<dyn CredentialStore> {
    #[cfg(windows)]
    {
        std::sync::Arc::new(WinCredentialStore::new())
    }
    #[cfg(not(windows))]
    {
        std::sync::Arc::new(MemoryCredentialStore::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_round_trip_overwrite_delete_and_exists() {
        let store = MemoryCredentialStore::new();
        assert_eq!(store.get(MODEL_CREDENTIAL_REF).unwrap(), None);
        assert!(!store.exists(MODEL_CREDENTIAL_REF).unwrap());

        store.set(MODEL_CREDENTIAL_REF, "sk-first").unwrap();
        assert_eq!(
            store.get(MODEL_CREDENTIAL_REF).unwrap().as_deref(),
            Some("sk-first")
        );
        assert!(store.exists(MODEL_CREDENTIAL_REF).unwrap());

        store.set(MODEL_CREDENTIAL_REF, "sk-second").unwrap();
        assert_eq!(
            store.get(MODEL_CREDENTIAL_REF).unwrap().as_deref(),
            Some("sk-second")
        );
        assert_eq!(store.len(), 1);

        store.delete(MODEL_CREDENTIAL_REF).unwrap();
        assert_eq!(store.get(MODEL_CREDENTIAL_REF).unwrap(), None);
        // Deleting again is a no-op.
        store.delete(MODEL_CREDENTIAL_REF).unwrap();
    }

    #[test]
    fn memory_store_rejects_invalid_inputs_without_echoing_secret() {
        let store = MemoryCredentialStore::new();
        assert_eq!(
            store.set("", "sk-secret"),
            Err(CredentialError::InvalidTarget)
        );
        assert_eq!(store.get("  "), Err(CredentialError::InvalidTarget));
        let empty = store.set(MODEL_CREDENTIAL_REF, "");
        assert!(matches!(empty, Err(CredentialError::InvalidSecret(_))));

        let too_long = "x".repeat(MAX_SECRET_BYTES + 1);
        let error = store.set(MODEL_CREDENTIAL_REF, &too_long).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("exceeds"));
        assert!(!message.contains("xxxxxxxx"));
    }

    #[test]
    fn memory_store_debug_is_redacted() {
        let store = MemoryCredentialStore::new();
        store
            .set(MODEL_CREDENTIAL_REF, "sk-super-secret-value")
            .unwrap();
        let debug = format!("{store:?}");
        assert!(!debug.contains("sk-super-secret-value"));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn credential_refs_are_canonical() {
        assert_eq!(MODEL_CREDENTIAL_REF, "metis/model/api_key");
        assert_eq!(mcp_credential_ref("Magpie"), "metis/mcp/magpie/token");
        assert_eq!(mcp_credential_ref(" magpie "), "metis/mcp/magpie/token");
        assert_eq!(mcp_credential_ref(""), "metis/mcp/default/token");
        assert_eq!(
            mcp_env_credential_ref("Local FS", "API_TOKEN"),
            "metis/mcp/local-fs/env/api_token"
        );
    }

    #[test]
    fn secret_blob_codec_round_trips_and_rejects_invalid_utf8() {
        let blob = encode_secret_blob("sk-中文-key").unwrap();
        assert_eq!(decode_secret_blob(&blob).unwrap(), "sk-中文-key");
        assert_eq!(decode_secret_blob(&[]).unwrap(), "");
        assert!(matches!(
            decode_secret_blob(&[0xff, 0xfe, 0xfd]),
            Err(CredentialError::Backend(_))
        ));
        assert!(encode_secret_blob("").is_err());
    }

    #[test]
    fn utf16_target_names_are_nul_terminated() {
        let encoded = to_utf16_null("metis/model/api_key");
        assert_eq!(*encoded.last().unwrap(), 0);
        assert_eq!(
            encoded.len(),
            "metis/model/api_key".encode_utf16().count() + 1
        );
        assert_eq!(to_utf16_null("").len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_store_round_trip_uses_unique_target() {
        let store = WinCredentialStore::new();
        let target = format!("metis/test/{}/round_trip", uuid::Uuid::new_v4().simple());
        assert_eq!(store.get(&target).unwrap(), None);
        store.set(&target, "sk-win-secret-中文").unwrap();
        assert_eq!(
            store.get(&target).unwrap().as_deref(),
            Some("sk-win-secret-中文")
        );
        assert!(store.exists(&target).unwrap());
        store.set(&target, "sk-win-second").unwrap();
        assert_eq!(
            store.get(&target).unwrap().as_deref(),
            Some("sk-win-second")
        );
        store.delete(&target).unwrap();
        assert_eq!(store.get(&target).unwrap(), None);
        // Deleting a missing entry is a no-op.
        store.delete(&target).unwrap();
    }
}
