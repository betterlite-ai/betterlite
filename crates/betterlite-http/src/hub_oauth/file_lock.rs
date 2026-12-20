use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;
use tokio::fs::{self, OpenOptions};
use tokio::time::{sleep, timeout as within};

#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

#[cfg(unix)]
const LOCK_FILE_MODE: u32 = 0o664;
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Error)]
pub enum LockError {
    #[error("the lock file {path} could not be opened: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the lock file {path} could not be locked: {source}")]
    Lock {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("The file lock '{path}' could not be acquired.")]
    Timeout { path: PathBuf },
}

async fn open_lock_file(path: &Path) -> Result<File, io::Error> {
    if let Some(directory) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(directory).await?;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    options.mode(LOCK_FILE_MODE).custom_flags(libc::O_NOFOLLOW);
    #[cfg(windows)]
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path).await?.into_std().await;
    // FILE_FLAG_OPEN_REPARSE_POINT opens the link itself, so its metadata says it is a symlink or junction
    #[cfg(windows)]
    if file.metadata()?.file_type().is_symlink() {
        return Err(io::Error::other(format!(
            "the lock file {} is a reparse point",
            path.display()
        )));
    }
    Ok(file)
}

async fn lock_when_free(file: &File, path: &Path) -> Result<(), LockError> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => sleep(POLL_INTERVAL).await,
            Err(TryLockError::Error(source)) => {
                return Err(LockError::Lock {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
    }
}

// huggingface_hub's WeakFileLock: an flock on a group-writable lock file, polled every 50 ms until the timeout; dropping the file releases it
pub async fn acquire(path: &Path, timeout: Duration) -> Result<File, LockError> {
    let open = |source| LockError::Open {
        path: path.to_path_buf(),
        source,
    };
    let file = open_lock_file(path).await.map_err(open)?;
    within(timeout, lock_when_free(&file, path))
        .await
        .map_err(|_elapsed| LockError::Timeout {
            path: path.to_path_buf(),
        })??;
    // filelock truncates and normalizes the mode only once it owns the lock, so a losing contender leaves the holder's file alone
    file.set_len(0).map_err(open)?;
    #[cfg(unix)]
    match file.set_permissions(Permissions::from_mode(LOCK_FILE_MODE)) {
        Ok(()) => {}
        Err(error) => {
            if matches!(error.kind(), io::ErrorKind::PermissionDenied) {
                tracing::debug!(%error, "the lock file keeps the mode its owner set");
            } else {
                return Err(LockError::Open {
                    path: path.to_path_buf(),
                    source: error,
                });
            }
        }
    }
    Ok(file)
}
