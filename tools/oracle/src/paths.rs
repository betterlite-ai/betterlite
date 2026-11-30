use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use thiserror::Error;

use betterlite_test_ports::reserved_port::ReservedPort;

use crate::OracleError;

mod tests;

#[derive(Debug, Error)]
pub enum PortError {
    #[error("cannot reserve a gateway port on 127.0.0.1")]
    Reserve(#[source] io::Error),
}

pub(crate) fn artifact_root() -> Result<PathBuf, OracleError> {
    let root = env::current_dir().map_err(|source| OracleError::Filesystem {
        path: PathBuf::from("."),
        source,
    })?;
    let path = root.join("target/oracle");
    fs::create_dir_all(&path).map_err(|source| OracleError::Filesystem {
        path: path.clone(),
        source,
    })?;
    Ok(path)
}

// ast-grep-ignore: no-one-line-functions - B10241's oracle-tests check reads ReservedPort in this file, and gateway::start keeps its guard under this name
pub(crate) fn free_port() -> Result<ReservedPort, PortError> {
    ReservedPort::bind().map_err(PortError::Reserve)
}

pub(crate) fn unique_id() -> Result<String, OracleError> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(OracleError::Clock)?;
    Ok(format!("{}-{}", process::id(), elapsed.as_nanos()))
}

pub(crate) fn safe_name(name: &str) -> String {
    let sanitized = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if sanitized.is_empty() {
        "case".to_owned()
    } else {
        sanitized
    }
}
