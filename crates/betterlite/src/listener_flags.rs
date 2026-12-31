use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};

use betterlite_server::server::listener::{ListenerOptions, RequestLimit, TlsFiles};
use betterlite_server_ops::worker_options::Backend;

mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerFlags {
    pub launcher: Option<Backend>,
    pub keepalive_timeout: Option<i64>,
    pub limit_concurrency: Option<NonZeroUsize>,
    pub max_requests_before_restart: Option<i64>,
    pub max_requests_before_restart_jitter: Option<i64>,
    pub ssl_certfile_path: Option<PathBuf>,
    pub ssl_keyfile_path: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ListenerFlagsError {
    #[error("--max_requests_before_restart_jitter must be nonnegative, got {value}")]
    NegativeJitter { value: i64 },
    #[error("{flag}: Value must be positive: {value}")]
    NegativeGunicornSetting { flag: &'static str, value: i64 },
}

pub fn listener_options(flags: &ListenerFlags) -> Result<ListenerOptions, ListenerFlagsError> {
    let (keep_alive_seconds, limit_concurrency, max_requests) = match flags.launcher {
        None => (
            flags.keepalive_timeout.unwrap_or(5),
            flags.limit_concurrency,
            request_limit(flags)?,
        ),
        Some(Backend::Gunicorn) => (2, None, request_limit(flags)?),
        Some(Backend::Hypercorn) => (5, None, None),
        Some(Backend::Granian) => (30, None, None),
    };
    let tls = flags
        .ssl_certfile_path
        .as_ref()
        .zip(flags.ssl_keyfile_path.as_ref())
        .map(|(certfile, keyfile)| TlsFiles {
            certfile: tls_path(certfile, flags.launcher),
            keyfile: tls_path(keyfile, flags.launcher),
        });
    Ok(ListenerOptions {
        keep_alive_seconds,
        limit_concurrency,
        max_requests,
        tls,
    })
}

fn request_limit(flags: &ListenerFlags) -> Result<Option<RequestLimit>, ListenerFlagsError> {
    let Some(limit) = flags.max_requests_before_restart else {
        return Ok(None);
    };
    let gunicorn = flags.launcher == Some(Backend::Gunicorn);
    if gunicorn && limit < 0 {
        return Err(ListenerFlagsError::NegativeGunicornSetting {
            flag: "--max_requests_before_restart",
            value: limit,
        });
    }
    let value = flags.max_requests_before_restart_jitter.unwrap_or_default();
    let jitter = u64::try_from(value).map_err(|_error| {
        if gunicorn {
            ListenerFlagsError::NegativeGunicornSetting {
                flag: "--max_requests_before_restart_jitter",
                value,
            }
        } else {
            ListenerFlagsError::NegativeJitter { value }
        }
    })?;
    // Gunicorn validates jitter even when an explicit zero disables recycling.
    Ok((!gunicorn || limit != 0).then_some(RequestLimit { limit, jitter }))
}

fn tls_path(path: &Path, launcher: Option<Backend>) -> PathBuf {
    match launcher {
        None | Some(Backend::Hypercorn) => path.to_path_buf(),
        Some(Backend::Gunicorn) => {
            let Some(name) = path.to_str() else {
                return path.to_path_buf();
            };
            // Gunicorn's str.strip also treats Python's four ASCII separators as whitespace.
            PathBuf::from(
                name.trim_matches(|ch: char| {
                    ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}')
                }),
            )
        }
        Some(Backend::Granian) => granian_path(path),
    }
}

fn granian_path(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            // pathlib preserves exactly two leading slashes on POSIX.
            Component::RootDir if bytes.starts_with(b"//") && !bytes.starts_with(b"///") => {
                normalized = PathBuf::from("//");
            }
            Component::Prefix(_)
            | Component::RootDir
            | Component::ParentDir
            | Component::Normal(_) => {
                normalized.push(part.as_os_str());
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }
    normalized
}
