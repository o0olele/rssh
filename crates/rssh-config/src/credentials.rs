use std::{collections::HashMap, sync::Mutex};

use thiserror::Error;

const KEYRING_SERVICE: &str = "rssh";

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("Credential ID must be nonempty and contain no NUL characters")]
    InvalidId,
    #[error("The stored credential could not be decoded")]
    InvalidSecret,
    #[error("System credential store error: {0}")]
    Keyring(#[source] keyring::Error),
    #[error("The in-memory credential store is unavailable")]
    MemoryUnavailable,
}

impl From<keyring::Error> for CredentialError {
    fn from(error: keyring::Error) -> Self {
        match error {
            keyring::Error::BadEncoding(_) | keyring::Error::BadDataFormat(..) => {
                Self::InvalidSecret
            }
            other => Self::Keyring(other),
        }
    }
}

/// Stores secrets under the opaque IDs referenced by session and agent profiles.
pub trait CredentialStore: Send + Sync {
    /// Stores a secret, replacing the previous value for the same ID.
    fn set_secret(&self, credential_id: &str, secret: &str) -> Result<(), CredentialError>;

    /// Returns `None` when the credential does not exist.
    fn get_secret(&self, credential_id: &str) -> Result<Option<String>, CredentialError>;

    /// Deletes a credential. A missing entry counts as success.
    fn delete_secret(&self, credential_id: &str) -> Result<(), CredentialError>;
}

/// Stores credentials in the platform's secure credential store.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyringCredentialStore;

impl KeyringCredentialStore {
    pub fn new() -> Self {
        Self
    }

    fn entry(credential_id: &str) -> Result<keyring::Entry, CredentialError> {
        validate_id(credential_id)?;
        keyring::Entry::new(KEYRING_SERVICE, credential_id).map_err(CredentialError::from)
    }
}

impl CredentialStore for KeyringCredentialStore {
    fn set_secret(&self, credential_id: &str, secret: &str) -> Result<(), CredentialError> {
        Self::entry(credential_id)?
            .set_password(secret)
            .map_err(CredentialError::from)
    }

    fn get_secret(&self, credential_id: &str) -> Result<Option<String>, CredentialError> {
        match Self::entry(credential_id)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn delete_secret(&self, credential_id: &str) -> Result<(), CredentialError> {
        match Self::entry(credential_id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Keeps credentials in memory for isolated tests.
#[derive(Default)]
pub struct MemoryCredentialStore {
    secrets: Mutex<HashMap<String, String>>,
}

impl MemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_secrets(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, HashMap<String, String>>, CredentialError> {
        self.secrets
            .lock()
            .map_err(|_| CredentialError::MemoryUnavailable)
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn set_secret(&self, credential_id: &str, secret: &str) -> Result<(), CredentialError> {
        validate_id(credential_id)?;
        self.lock_secrets()?
            .insert(credential_id.to_owned(), secret.to_owned());
        Ok(())
    }

    fn get_secret(&self, credential_id: &str) -> Result<Option<String>, CredentialError> {
        validate_id(credential_id)?;
        Ok(self.lock_secrets()?.get(credential_id).cloned())
    }

    fn delete_secret(&self, credential_id: &str) -> Result<(), CredentialError> {
        validate_id(credential_id)?;
        self.lock_secrets()?.remove(credential_id);
        Ok(())
    }
}

fn validate_id(credential_id: &str) -> Result<(), CredentialError> {
    if credential_id.is_empty() || credential_id.contains('\0') {
        return Err(CredentialError::InvalidId);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_creates_replaces_and_deletes_credentials() {
        let memory = MemoryCredentialStore::new();
        let store: &dyn CredentialStore = &memory;
        assert_eq!(store.get_secret("password").unwrap(), None);

        store.set_secret("password", "first secret").unwrap();
        store.set_secret("passphrase", "").unwrap();
        assert_eq!(
            store.get_secret("password").unwrap().as_deref(),
            Some("first secret")
        );

        store.set_secret("password", "replacement🔑").unwrap();
        assert_eq!(
            store.get_secret("password").unwrap().as_deref(),
            Some("replacement🔑")
        );

        store.delete_secret("password").unwrap();
        store.delete_secret("password").unwrap();
        assert_eq!(store.get_secret("password").unwrap(), None);
        assert_eq!(store.get_secret("passphrase").unwrap().as_deref(), Some(""));
    }

    #[test]
    fn credential_stores_reject_invalid_ids_before_accessing_storage() {
        let memory = MemoryCredentialStore::new();
        let native = KeyringCredentialStore::new();
        for store in [&memory as &dyn CredentialStore, &native] {
            for id in ["", "invalid\0id"] {
                assert!(matches!(
                    store.set_secret(id, "secret"),
                    Err(CredentialError::InvalidId)
                ));
                assert!(matches!(
                    store.get_secret(id),
                    Err(CredentialError::InvalidId)
                ));
                assert!(matches!(
                    store.delete_secret(id),
                    Err(CredentialError::InvalidId)
                ));
            }
        }
    }

    #[test]
    fn credential_errors_discard_undecodable_secret_bytes() {
        let error = CredentialError::from(keyring::Error::BadEncoding(vec![0xFF]));
        assert!(matches!(error, CredentialError::InvalidSecret));
        assert!(std::error::Error::source(&error).is_none());
    }
}
