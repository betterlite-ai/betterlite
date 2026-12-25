mod tests;

use std::num::NonZeroUsize;
use std::path::PathBuf;

use betterlite_server::server::listener::{ListenerOptions, RequestLimit, TlsFiles};
use betterlite_server_ops::worker_options::Backend;
use thiserror::Error;

const LIMIT_FLAG: &str = "--max_requests_before_restart";
const JITTER_FLAG: &str = "--max_requests_before_restart_jitter";
// uvicorn's timeout_keep_alive default; LiteLLM passes the flag only when it is given
const UVICORN_KEEP_ALIVE: i64 = 5;
// uvicorn's gunicorn worker reads gunicorn's keepalive, which LiteLLM never sets
const GUNICORN_KEEP_ALIVE: i64 = 2;
const HYPERCORN_KEEP_ALIVE: i64 = 5;
// granian's HTTP/1 header_read_timeout of 30000 ms, which its hyper server also uses as the idle limit
const GRANIAN_KEEP_ALIVE: i64 = 30;

// run_server's listener flags after their env fallbacks; a launcher of None is uvicorn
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

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ListenerFlagsError {
    // uvicorn draws random.randint(0, jitter) for its limit, which raises on a negative bound
    #[error(
        "Invalid value for '--max_requests_before_restart_jitter': {value} is negative, and uvicorn draws the jitter from 0 up to it"
    )]
    NegativeJitter { value: i64 },
    #[error("Invalid value for '{flag}': Value must be positive: {value}")]
    NegativeGunicornSetting { flag: &'static str, value: i64 },
}

pub fn listener_options(flags: &ListenerFlags) -> Result<ListenerOptions, ListenerFlagsError> {
    // every launcher skips TLS unless both paths are given
    let tls = flags
        .ssl_certfile_path
        .clone()
        .zip(flags.ssl_keyfile_path.clone())
        .map(|(certfile, keyfile)| TlsFiles { certfile, keyfile });
    let Some(launcher) = flags.launcher else {
        return Ok(ListenerOptions {
            keep_alive_seconds: flags.keepalive_timeout.unwrap_or(UVICORN_KEEP_ALIVE),
            limit_concurrency: flags.limit_concurrency,
            max_requests: uvicorn_limit(flags)?,
            tls,
        });
    };
    // LiteLLM hands --limit_concurrency to uvicorn alone
    let (keep_alive_seconds, max_requests) = match launcher {
        Backend::Gunicorn => (GUNICORN_KEEP_ALIVE, gunicorn_limit(flags)?),
        Backend::Hypercorn => (HYPERCORN_KEEP_ALIVE, None),
        Backend::Granian => (GRANIAN_KEEP_ALIVE, None),
    };
    Ok(ListenerOptions {
        keep_alive_seconds,
        limit_concurrency: None,
        max_requests,
        tls,
    })
}

// the jitter reaches uvicorn only next to a limit, and a limit of 0 stops it at its first tick
fn uvicorn_limit(flags: &ListenerFlags) -> Result<Option<RequestLimit>, ListenerFlagsError> {
    let Some(limit) = flags.max_requests_before_restart else {
        return Ok(None);
    };
    let value = flags.max_requests_jitter.unwrap_or(0);
    let jitter =
        u64::try_from(value).map_err(|_negative| ListenerFlagsError::NegativeJitter { value })?;
    Ok(Some(RequestLimit { limit, jitter }))
}

// gunicorn's validate_pos_int checks the limit, then the jitter, and its limit of 0 means none
fn gunicorn_limit(flags: &ListenerFlags) -> Result<Option<RequestLimit>, ListenerFlagsError> {
    let Some(limit) = flags.max_requests_before_restart else {
        return Ok(None);
    };
    if limit < 0 {
        return Err(ListenerFlagsError::NegativeGunicornSetting {
            flag: LIMIT_FLAG,
            value: limit,
        });
    }
    let value = flags.max_requests_jitter.unwrap_or(0);
    let jitter =
        u64::try_from(value).map_err(|_negative| ListenerFlagsError::NegativeGunicornSetting {
            flag: JITTER_FLAG,
            value,
        })?;
    if limit == 0 {
        return Ok(None);
    }
    Ok(Some(RequestLimit { limit, jitter }))
}
