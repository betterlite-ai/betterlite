use std::io;
use std::path::Path;

#[cfg(unix)]
use tokio::fs;
use tokio::fs::{DirBuilder, OpenOptions};
use tokio::io::AsyncWriteExt as _;

#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

#[cfg(unix)]
const SECRET_FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const SECRET_DIR_MODE: u32 = 0o700;

// huggingface_hub's _write_secret: the file and its folder end up owner-only, and a chmod that fails is ignored
pub async fn write_secret(path: &Path, content: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(directory) = parent {
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(SECRET_DIR_MODE);
        builder.create(directory).await?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(SECRET_FILE_MODE);
    let mut file = options.open(path).await?;
    file.write_all(content.as_bytes()).await?;
    file.flush().await?;
    drop(file);
    #[cfg(unix)]
    if let Err(error) = fs::set_permissions(path, Permissions::from_mode(SECRET_FILE_MODE)).await {
        tracing::debug!(%error, "the secret file keeps its mode");
    }
    #[cfg(unix)]
    if let Some(directory) = parent
        && let Err(error) =
            fs::set_permissions(directory, Permissions::from_mode(SECRET_DIR_MODE)).await
    {
        tracing::debug!(%error, "the secret folder keeps its mode");
    }
    Ok(())
}
