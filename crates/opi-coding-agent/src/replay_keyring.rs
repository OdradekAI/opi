//! Restartable keychain for product differential replays. Test-only.

use std::io::Write;
use std::path::PathBuf;

use sha2::{Digest, Sha256};

// Both the binary and library test targets use the same fake store.
use super::credential_store::{BackendError, KeyringBackend};

pub(crate) struct ReplayKeyring(pub(crate) PathBuf);

impl ReplayKeyring {
    fn entry(&self, service: &str, provider: &str) -> PathBuf {
        let id = format!("{:x}", Sha256::digest(provider.as_bytes()));
        self.0.join(format!("{service}-{id}"))
    }
}

fn backend_error(_: std::io::Error) -> BackendError {
    BackendError::Other("synthetic keychain I/O failed".into())
}

impl KeyringBackend for ReplayKeyring {
    fn get(&self, service: &str, provider: &str) -> Result<Option<String>, BackendError> {
        match std::fs::read_to_string(self.entry(service, provider)) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(backend_error(error)),
        }
    }

    fn set(&self, service: &str, provider: &str, value: &str) -> Result<(), BackendError> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.0).map_err(backend_error)?;
        temp.write_all(value.as_bytes()).map_err(backend_error)?;
        temp.as_file().sync_all().map_err(backend_error)?;
        temp.persist(self.entry(service, provider))
            .map_err(|error| backend_error(error.error))?;
        Ok(())
    }

    fn delete(&self, service: &str, provider: &str) -> Result<(), BackendError> {
        match std::fs::remove_file(self.entry(service, provider)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(backend_error(error)),
        }
    }
}
