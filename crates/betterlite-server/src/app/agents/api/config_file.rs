use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use tokio::task::JoinSet;

// the agents and MCP publications rewrite the config file under its exclusive lock, off the runtime, so neither list is lost
pub async fn edit_config_file<E, Edit>(path: PathBuf, edit: Edit) -> Result<(), E>
where
    E: From<ConfigStateError> + Send + 'static,
    Edit: FnOnce(&Path) -> Result<String, E> + Send + 'static,
{
    let target = path.clone();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || locked_edit(&target, edit));
    let source = match tasks.join_next().await {
        Some(Ok(edited)) => return edited,
        Some(Err(joined)) => io::Error::other(joined),
        None => io::Error::from(ErrorKind::Interrupted),
    };
    Err(E::from(ConfigStateError::WriteConfigFile { path, source }))
}

// the lock lives on the open file and ends when it drops, after the write
fn locked_edit<E, Edit>(path: &Path, edit: Edit) -> Result<(), E>
where
    E: From<ConfigStateError>,
    Edit: FnOnce(&Path) -> Result<String, E>,
{
    let failed = |source: io::Error| {
        E::from(ConfigStateError::WriteConfigFile {
            path: path.to_path_buf(),
            source,
        })
    };
    let file = File::options()
        .read(true)
        .write(true)
        .open(path)
        .map_err(failed)?;
    file.lock().map_err(failed)?;
    let yaml = edit(path)?;
    fs::write(path, yaml).map_err(failed)
}
