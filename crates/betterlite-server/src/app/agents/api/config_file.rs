pub(crate) mod mcp;
pub(crate) mod tests;

use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use tokio::fs::File as AsyncFile;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

pub const LOCK_WAIT: Duration = Duration::from_secs(10);
const LOCK_RETRY: Duration = Duration::from_millis(20);

pub struct LockedConfig {
    path: PathBuf,
    file: File,
}

impl LockedConfig {
    pub async fn open(path: PathBuf, wait: Duration) -> Result<Self, ConfigStateError> {
        let failed = |source| ConfigStateError::WriteConfigFile {
            path: path.clone(),
            source,
        };
        // A duplicate needs only a readable handle, even on a read-only mount.
        let file = AsyncFile::open(&path)
            .await
            .map_err(failed)?
            .into_std()
            .await;
        match timeout(wait, locked(&file)).await {
            Ok(Ok(())) => Ok(Self { path, file }),
            Ok(Err(source)) => Err(failed(source)),
            Err(_elapsed) => Err(failed(io::Error::from(ErrorKind::TimedOut))),
        }
    }

    pub async fn edit<E, Outcome, Edit>(self, edit: Edit) -> Result<Outcome, E>
    where
        E: From<ConfigStateError> + Send + 'static,
        Outcome: Send + 'static,
        Edit: FnOnce(&Path) -> Result<Outcome, E> + Send + 'static,
    {
        let path = self.path.clone();
        let mut tasks = JoinSet::new();
        tasks.spawn_blocking(move || {
            let edited = edit(&self.path);
            drop(self.file);
            edited
        });
        let source = match tasks.join_next().await {
            Some(Ok(edited)) => return edited,
            Some(Err(joined)) => io::Error::other(joined),
            None => io::Error::from(ErrorKind::Interrupted),
        };
        Err(E::from(ConfigStateError::WriteConfigFile { path, source }))
    }
}

async fn locked(file: &File) -> io::Result<()> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => sleep(LOCK_RETRY).await,
            Err(TryLockError::Error(source)) => return Err(source),
        }
    }
}

pub fn write_config(path: &Path, yaml: &str) -> Result<(), ConfigStateError> {
    fs::write(path, yaml).map_err(|source| ConfigStateError::WriteConfigFile {
        path: path.to_path_buf(),
        source,
    })
}
