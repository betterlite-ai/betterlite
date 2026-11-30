use std::fs::create_dir_all;
use std::future::Future;
use std::io;
use std::path::Path;

#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

use tokio::fs;
use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub const FILE_LIMIT: usize = 0x0010_0000;

pub trait FileAccess {
    fn ensure_dir(&mut self, path: &Path) -> io::Result<()>;
    fn read(&mut self, path: &Path) -> impl Future<Output = io::Result<Vec<u8>>> + Send;
    fn write(&mut self, path: &Path, content: &[u8])
    -> impl Future<Output = io::Result<()>> + Send;
}

#[derive(Debug, Default)]
pub struct LocalFiles;

impl FileAccess for LocalFiles {
    fn ensure_dir(&mut self, path: &Path) -> io::Result<()> {
        if path.as_os_str().is_empty() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        if path.exists() {
            Ok(())
        } else {
            create_dir_all(path)
        }
    }

    async fn read(&mut self, path: &Path) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        fs::File::open(path)
            .await?
            .take(0x0010_0001)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > FILE_LIMIT {
            return Err(io::Error::other("the Copilot token file is too large"));
        }
        Ok(bytes)
    }

    async fn write(&mut self, path: &Path, content: &[u8]) -> io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(path).await?;
        #[cfg(unix)]
        file.set_permissions(Permissions::from_mode(0o600)).await?;
        write_and_flush(&mut file, content).await
    }
}

// tokio's file write finishes in a blocking task, so only the flush waits for it and carries a failed write
async fn write_and_flush<W>(file: &mut W, content: &[u8]) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    file.write_all(content).await?;
    file.flush().await
}

mod tests;
