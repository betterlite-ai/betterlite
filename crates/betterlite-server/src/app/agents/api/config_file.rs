pub(crate) mod tests;

use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use tokio::fs::File as AsyncFile;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

// how long a save waits for another writer's lock on the config file before it fails
pub const LOCK_WAIT: Duration = Duration::from_secs(10);
const LOCK_RETRY: Duration = Duration::from_millis(20);

// the text to write, None when the edit changes nothing, and what the edit decided
pub struct FileEdit<Outcome> {
    pub yaml: Option<String>,
    pub outcome: Outcome,
}

// the agents and MCP publications edit the config file under its exclusive lock, so neither list is lost
pub async fn edit_config_file<E, Outcome, Edit>(
    path: PathBuf,
    wait: Duration,
    edit: Edit,
) -> Result<Outcome, E>
where
    E: From<ConfigStateError> + Send + 'static,
    Outcome: Send + 'static,
    Edit: FnOnce(&Path) -> Result<FileEdit<Outcome>, E> + Send + 'static,
{
    let failed = |source: io::Error| {
        E::from(ConfigStateError::WriteConfigFile {
            path: path.clone(),
            source,
        })
    };
    // A duplicate needs only a readable handle. Defer write access until the edit produces text.
    let opened = AsyncFile::open(&path).await;
    let file = opened.map_err(failed)?.into_std().await;
    // the lock is only ever tried, so a request dropped while it waits never writes the file
    match timeout(wait, locked(&file)).await {
        Ok(Ok(())) => {}
        Ok(Err(source)) => return Err(failed(source)),
        Err(_elapsed) => return Err(failed(io::Error::from(ErrorKind::TimedOut))),
    }
    let target = path.clone();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || {
        let edited = written(&target, edit);
        drop(file);
        edited
    });
    let source = match tasks.join_next().await {
        Some(Ok(edited)) => return edited,
        Some(Err(joined)) => io::Error::other(joined),
        None => io::Error::from(ErrorKind::Interrupted),
    };
    Err(failed(source))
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

fn written<E, Outcome, Edit>(path: &Path, edit: Edit) -> Result<Outcome, E>
where
    E: From<ConfigStateError>,
    Edit: FnOnce(&Path) -> Result<FileEdit<Outcome>, E>,
{
    let FileEdit { yaml, outcome } = edit(path)?;
    if let Some(text) = yaml {
        fs::write(path, text).map_err(|source| {
            E::from(ConfigStateError::WriteConfigFile {
                path: path.to_path_buf(),
                source,
            })
        })?;
    }
    Ok(outcome)
}
