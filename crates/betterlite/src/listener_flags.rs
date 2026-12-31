use std::num::NonZeroUsize;
use std::path::PathBuf;

use betterlite_server::server::listener::{ListenerOptions, RequestLimit, TlsFiles};
use betterlite_server_ops::worker_options::Backend;

mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerFlags {
    pub launcher: Option<Backend>,
    pub keepalive_timeout: Option<i64>,
    pub limit_concurrency: Option<NonZeroUsize>,
    pub max_requests_before_restart: Option<i64>,
    pub max_requests_jitter: Option<i64>,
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
            uvicorn_limit(flags)?,
        ),
        Some(Backend::Gunicorn) => (2, None, gunicorn_limit(flags)?),
        Some(Backend::Hypercorn) => (5, None, None),
        Some(Backend::Granian) => (30, None, None),
    };
    let tls = flags
        .ssl_certfile_path
        .as_ref()
        .zip(flags.ssl_keyfile_path.as_ref())
        .map(|(certfile, keyfile)| TlsFiles {
            certfile: certfile.clone(),
            keyfile: keyfile.clone(),
        });
    Ok(ListenerOptions {
        keep_alive_seconds,
        limit_concurrency,
        max_requests,
        tls,
    })
}

fn uvicorn_limit(flags: &ListenerFlags) -> Result<Option<RequestLimit>, ListenerFlagsError> {
    let Some(limit) = flags.max_requests_before_restart else {
        return Ok(None);
    };
    let value = flags.max_requests_jitter.unwrap_or_default();
    let jitter =
        u64::try_from(value).map_err(|_error| ListenerFlagsError::NegativeJitter { value })?;
    Ok(Some(RequestLimit { limit, jitter }))
}

fn gunicorn_limit(flags: &ListenerFlags) -> Result<Option<RequestLimit>, ListenerFlagsError> {
    let Some(limit) = flags.max_requests_before_restart else {
        return Ok(None);
    };
    if limit < 0 {
        return Err(ListenerFlagsError::NegativeGunicornSetting {
            flag: "--max_requests_before_restart",
            value: limit,
        });
    }
    // Gunicorn validates jitter even when an explicit zero disables recycling.
    let value = flags.max_requests_jitter.unwrap_or_default();
    let jitter =
        u64::try_from(value).map_err(|_error| ListenerFlagsError::NegativeGunicornSetting {
            flag: "--max_requests_before_restart_jitter",
            value,
        })?;
    Ok((limit != 0).then_some(RequestLimit { limit, jitter }))
}
