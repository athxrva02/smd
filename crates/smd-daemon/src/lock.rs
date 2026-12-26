//! Exclusive advisory workspace authority lock and owner-only `.smd/` layout
//! (STORAGE.md §§1–2, W06).
//!
//! Uses Rust std's cross-platform `File::try_lock()` (zero unsafe code).
//! The lock inode `.smd/authority.lock` is never unlinked or replaced to break
//! contention; owner metadata is purely diagnostic.

use serde::{Deserialize, Serialize};
use smd_types::{ErrorKind, Result, SmdError};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Standard private directory layout under `<workspace>/.smd/`.
#[derive(Clone, Debug)]
pub struct WorkspacePaths {
    pub workspace_root: PathBuf,
    pub smd_dir: PathBuf,
    pub lock_path: PathBuf,
    pub state_db_path: PathBuf,
    pub runtime_dir: PathBuf,
    pub exports_dir: PathBuf,
}

impl WorkspacePaths {
    pub fn new(workspace_root: impl AsRef<Path>) -> Self {
        let workspace_root = workspace_root.as_ref().to_path_buf();
        let smd_dir = workspace_root.join(".smd");
        Self {
            lock_path: smd_dir.join("authority.lock"),
            state_db_path: smd_dir.join("state.sqlite"),
            runtime_dir: smd_dir.join("runtime"),
            exports_dir: smd_dir.join("exports"),
            smd_dir,
            workspace_root,
        }
    }

    /// Ensure `.smd/`, `.smd/runtime/`, and `.smd/exports/` exist as owner-only (`0700`)
    /// non-symlink directories.
    pub fn ensure_private_dirs(&self) -> Result<()> {
        for dir in [&self.smd_dir, &self.runtime_dir, &self.exports_dir] {
            ensure_owner_dir(dir)?;
        }
        Ok(())
    }
}

fn ensure_owner_dir(dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(SmdError::new(
                ErrorKind::InvalidPath,
                format!("expected non-symlink directory at {}", dir.display()),
            ));
        }
    } else {
        fs::create_dir_all(dir)
            .map_err(|e| SmdError::new(ErrorKind::StoreUnavailable, e.to_string()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o700);
        fs::set_permissions(dir, perms)
            .map_err(|e| SmdError::new(ErrorKind::StoreUnavailable, e.to_string()))?;
    }
    Ok(())
}

/// Diagnostic metadata written inside `.smd/authority.lock` AFTER acquiring the OS lock.
/// Never used as proof that an active lock may be stolen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockOwnerMetadata {
    pub pid: u32,
    pub server_instance_id: Uuid,
    pub started_at_ms: u64,
}

/// Exclusive OS advisory lock held on `.smd/authority.lock` for the authority's lifetime.
///
/// Releasing the lock happens when `AuthorityLock` is dropped (shutdown MUST drop it last).
/// The lock file itself is intentionally never removed on drop so its inode remains stable.
pub struct AuthorityLock {
    path: PathBuf,
    file: File,
    owner: LockOwnerMetadata,
}

impl AuthorityLock {
    /// Acquire the exclusive workspace authority lock on `paths.lock_path`.
    /// A second concurrent authority fails immediately with `ErrorKind::Busy`.
    pub fn acquire(
        paths: &WorkspacePaths,
        server_instance_id: Uuid,
        started_at_ms: u64,
    ) -> Result<Self> {
        paths.ensure_private_dirs()?;
        if let Ok(meta) = fs::symlink_metadata(&paths.lock_path)
            && meta.file_type().is_symlink()
        {
            return Err(SmdError::new(
                ErrorKind::InvalidPath,
                "refusing to lock symlink authority.lock",
            ));
        }

        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&paths.lock_path)
            .map_err(|e| SmdError::new(ErrorKind::StoreUnavailable, e.to_string()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&paths.lock_path, fs::Permissions::from_mode(0o600));
        }

        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(SmdError::new(
                    ErrorKind::Busy,
                    format!(
                        "workspace authority lock already held: {}",
                        paths.lock_path.display()
                    ),
                ));
            }
            Err(fs::TryLockError::Error(err)) => {
                return Err(SmdError::new(
                    ErrorKind::StoreUnavailable,
                    format!("failed acquiring workspace lock: {err}"),
                ));
            }
        }

        let owner = LockOwnerMetadata {
            pid: std::process::id(),
            server_instance_id,
            started_at_ms,
        };
        let encoded = serde_json::to_vec_pretty(&owner)
            .map_err(|e| SmdError::new(ErrorKind::StoreUnavailable, e.to_string()))?;
        file.set_len(0)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
            .and_then(|_| file.write_all(&encoded))
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_data())
            .map_err(|e| SmdError::new(ErrorKind::StoreUnavailable, e.to_string()))?;

        Ok(Self {
            path: paths.lock_path.clone(),
            file,
            owner,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn owner(&self) -> &LockOwnerMetadata {
        &self.owner
    }
}

impl Drop for AuthorityLock {
    fn drop(&mut self) {
        // Release advisory lock; deliberately keep the `.smd/authority.lock` inode intact.
        let _ = self.file.unlock();
    }
}
