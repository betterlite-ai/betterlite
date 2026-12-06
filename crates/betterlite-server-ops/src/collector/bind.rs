use std::io;
use std::path::Path;

use betterlite_config::collector::CollectorAddress;
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};

use super::server::CollectorError;

pub(super) enum Listener {
    Unix(UnixListener),
    Tcp(TcpListener),
}

pub(super) enum AcceptedStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Listener {
    pub(super) async fn accept(&self) -> io::Result<AcceptedStream> {
        match self {
            Self::Unix(listener) => listener
                .accept()
                .await
                .map(|(stream, _address)| AcceptedStream::Unix(stream)),
            Self::Tcp(listener) => listener
                .accept()
                .await
                .map(|(stream, _address)| AcceptedStream::Tcp(stream)),
        }
    }
}

// B1708's address: the parent folder is created and a stale socket path removed, as asyncio's start_server does.
pub(super) async fn bind(address: &CollectorAddress) -> Result<Listener, CollectorError> {
    match address {
        CollectorAddress::Unix { path } => {
            if let Some(parent) = Path::new(path).parent()
                && !parent.as_os_str().is_empty()
            {
                tokio::fs::create_dir_all(parent).await.map_err(|source| {
                    CollectorError::Directory {
                        path: path.clone(),
                        source,
                    }
                })?;
            }
            if let Err(source) = tokio::fs::remove_file(path).await
                && source.kind() != io::ErrorKind::NotFound
            {
                return Err(CollectorError::StaleSocket {
                    path: path.clone(),
                    source,
                });
            }
            let listener =
                UnixListener::bind(path)
                    .await
                    .map_err(|source| CollectorError::Bind {
                        address: format!("unix://{path}"),
                        source,
                    })?;
            Ok(Listener::Unix(listener))
        }
        CollectorAddress::Tcp { host, port } => {
            let listener = TcpListener::bind((host.as_str(), *port))
                .await
                .map_err(|source| CollectorError::Bind {
                    address: format!("tcp://{host}:{port}"),
                    source,
                })?;
            Ok(Listener::Tcp(listener))
        }
    }
}
