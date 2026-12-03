//! Workspace-scoped renderer ownership. Both new remote and native hosts use it.

use std::error::Error;
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use bevy::prelude::Resource;

#[derive(Resource, Clone)]
pub(crate) struct HostProjectRegistry(pub(crate) PathBuf);

/// Held until the Bevy owner and its resources have been dropped. Never delete
/// the lock file: another process could otherwise lock a different file identity.
pub(crate) struct RenderOwnerLease {
    _file: File,
}

/// Failure to acquire the workspace-wide renderer lease. The underlying
/// platform error remains available to both Native and Remote callers.
#[derive(Debug)]
pub(crate) enum RenderOwnerLeaseError {
    ResolveWorkspace(io::Error),
    OpenLock(io::Error),
    AcquireLock(TryLockError),
}

impl fmt::Display for RenderOwnerLeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ResolveWorkspace(error) => write!(f, "Resolve workspace directory: {error}"),
            Self::OpenLock(error) => write!(f, "Open renderer ownership lock: {error}"),
            Self::AcquireLock(error) => write!(f, "Workspace renderer owner is unavailable: {error:?}"),
        }
    }
}

impl Error for RenderOwnerLeaseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ResolveWorkspace(error) | Self::OpenLock(error) => Some(error),
            // Contention is a distinct semantic outcome, not a fabricated I/O error.
            Self::AcquireLock(TryLockError::WouldBlock) => None,
            Self::AcquireLock(TryLockError::Error(error)) => Some(error),
        }
    }
}

impl RenderOwnerLease {
    pub(crate) fn acquire(registry: &Path) -> Result<Self, RenderOwnerLeaseError> {
        let parent = registry.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let parent = parent.canonicalize().map_err(RenderOwnerLeaseError::ResolveWorkspace)?;
        let lock_path = parent.join(".usdview-render-owner.lock");
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(&lock_path).map_err(RenderOwnerLeaseError::OpenLock)?;
        file.try_lock().map_err(RenderOwnerLeaseError::AcquireLock)?;
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/app/render_owner_tests.rs"]
mod tests;
