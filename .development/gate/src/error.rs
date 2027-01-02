use std::error;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::string::FromUtf8Error;

use thiserror::Error;
use toml::de;

#[derive(Debug, Error)]
pub(crate) enum GateError {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot write {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
    #[error("cannot lock {path}: {source}")]
    Lock { path: PathBuf, source: io::Error },
    #[error("{path} does not match its format: {source}")]
    Yaml {
        path: PathBuf,
        source: Box<serde_saphyr::Error>,
    },
    #[error("{path} is not valid TOML: {source}")]
    Toml {
        path: PathBuf,
        source: Box<de::Error>,
    },
    #[error("{what} does not match its format: {source}")]
    Json {
        what: String,
        source: serde_json::Error,
    },
    #[error("{what} printed bytes that are not UTF-8: {source}")]
    Utf8 { what: String, source: FromUtf8Error },
    #[error("cannot run {program}: {source}")]
    Spawn { program: String, source: io::Error },
    #[error("git {args} failed ({status}): {output}")]
    Git {
        args: String,
        status: ExitStatus,
        output: String,
    },
    #[error("{0} is set but not valid UTF-8")]
    NotUnicode(&'static str),
    #[error("no base commit: set GATE_BASE or create a main branch")]
    NoBase,
    #[error("{0} is not in .development/backlog/")]
    UnknownTask(String),
    #[error("the backlog is not valid: {0}")]
    Backlog(String),
    #[error("{0} has no task file yet")]
    NoTaskFile(String),
    #[error("{0} is not an optional check in .development/checks.yaml")]
    UnknownCheck(String),
    #[error("invalid check selection: {0}")]
    Selection(String),
    #[error("invalid glob {pattern}: {source}")]
    Glob {
        pattern: String,
        source: Box<globset::Error>,
    },
    #[error("cannot dispatch {task}: {reason}")]
    Dispatch { task: String, reason: String },
    #[error("cannot dispatch {task}: {reason}")]
    Unavailable { task: String, reason: String },
    #[error("{program} failed: {stderr}")]
    Failed { program: String, stderr: String },
    #[error("cannot parse {path} as Rust: {source}")]
    RustParse { path: PathBuf, source: syn::Error },
    #[error("shard {index} is not between 1 and {count}")]
    Shard { index: u16, count: u16 },
    #[error("cannot read {what}: {source}")]
    Affected {
        what: String,
        source: Box<dyn error::Error + Send + Sync>,
    },
    #[error("{path} calls {operation}, and no helper_group! in tools/oracle/src/helpers lists it")]
    UnknownOperation { path: PathBuf, operation: String },
}
