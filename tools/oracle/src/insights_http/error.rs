#![cfg(test)]

use std::io;

use thiserror::Error;
use tokio::task::JoinError;
use tokio::time::error::Elapsed;

use crate::OracleError;

#[derive(Debug, Error)]
pub(crate) enum InsightsHttpError {
    #[error("a gateway of the pair did not start")]
    Startup(#[source] Box<OracleError>),
    #[error("a fixture socket or file failed")]
    Io(#[source] io::Error),
    #[error("the fixture certificate could not be made")]
    Certificate(#[source] rcgen::Error),
    #[error("the fixture TLS configuration was refused")]
    Tls(#[source] rustls::Error),
    #[error("a fixture HTTP connection failed")]
    Http(#[source] hyper::Error),
    #[error("a fixture handshake passed its deadline")]
    Deadline(#[source] Elapsed),
    #[error("a fixture task did not finish")]
    Join(#[source] JoinError),
    #[error("the fixture certificate path is not UTF-8")]
    CaPath,
}
