pub(crate) mod gate;
mod tests;
mod tls;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use hyper::server::conn::http1::Builder;
use rand::RngExt as _;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError, SysRng};
use rustls::pki_types::pem;
use thiserror::Error;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use self::gate::Gate;
use super::connections::configure_connection_builder;
use crate::admission_control::in_flight::InFlightRequests;

// hyper adds the keep-alive to the current Instant, which panics on overflow; u32::MAX seconds outlasts any run
const KEEP_ALIVE_CEILING: Duration = Duration::from_secs(4_294_967_295);

// uvicorn's listener settings as LiteLLM's run_server hands them over
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerOptions {
    // click and uvicorn take any int, and a value of 0 or less closes after each response
    pub keep_alive_seconds: i64,
    pub limit_concurrency: Option<NonZeroUsize>,
    pub max_requests: Option<RequestLimit>,
    pub tls: Option<TlsFiles>,
}

// uvicorn's defaults: timeout_keep_alive 5 and none of the other settings
impl Default for ListenerOptions {
    fn default() -> Self {
        Self {
            keep_alive_seconds: 5,
            limit_concurrency: None,
            max_requests: None,
            tls: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestLimit {
    pub limit: i64,
    pub jitter: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    pub certfile: PathBuf,
    pub keyfile: PathBuf,
}

// what Starlette's request.url.scheme would say for the connection a request came in on
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestScheme {
    Http,
    Https,
}

#[derive(Debug, Error)]
pub enum ListenerError {
    #[error("could not read the TLS certificate file {}", path.display())]
    Certificate {
        path: PathBuf,
        #[source]
        source: pem::Error,
    },
    #[error("the TLS certificate file {} holds no certificate", path.display())]
    NoCertificate { path: PathBuf },
    #[error("could not read an unencrypted private key from the TLS key file {}", path.display())]
    Key {
        path: PathBuf,
        #[source]
        source: pem::Error,
    },
    #[error(
        "the TLS certificate file {} and key file {} make no server configuration",
        certfile.display(),
        keyfile.display()
    )]
    Config {
        certfile: PathBuf,
        keyfile: PathBuf,
        #[source]
        source: Box<rustls::Error>,
    },
    #[error("could not seed the request limit jitter: {source}")]
    Random {
        #[from]
        source: SysError,
    },
}

// what every connection of one run shares: the options read once, the TLS files loaded and the request limit drawn
#[derive(Clone)]
pub(crate) struct Listening {
    pub(crate) builder: Builder,
    pub(crate) tls: Option<TlsAcceptor>,
    pub(crate) gate: Arc<Gate>,
    pub(crate) max_requests: Option<i64>,
    pub(crate) drain: CancellationToken,
}

impl Listening {
    pub(crate) fn prepare(
        options: &ListenerOptions,
        in_flight: Arc<InFlightRequests>,
    ) -> Result<Self, ListenerError> {
        let keep_alive = u64::try_from(options.keep_alive_seconds)
            .ok()
            .filter(|seconds| *seconds > 0)
            .map(|seconds| Duration::from_secs(seconds).min(KEEP_ALIVE_CEILING));
        // uvicorn draws the jitter once per process, so the limit never moves while responses are counted
        let max_requests = match &options.max_requests {
            Some(requests) => {
                let mut random = StdRng::try_from_rng(&mut SysRng)?;
                let jitter = random.random_range(0..=requests.jitter);
                Some(requests.limit.saturating_add_unsigned(jitter))
            }
            None => None,
        };
        let gate = Gate {
            open: AtomicUsize::new(0),
            completed: AtomicU64::new(0),
            limit: options.limit_concurrency,
            closing: keep_alive.is_none(),
            in_flight,
        };
        Ok(Self {
            builder: configure_connection_builder(keep_alive),
            tls: options.tls.as_ref().map(tls::acceptor).transpose()?,
            gate: Arc::new(gate),
            max_requests,
            drain: CancellationToken::new(),
        })
    }

    // uvicorn's on_tick: the run stops once the completed responses reach the drawn limit, so 0 or less stops at once
    pub(crate) fn limit_reached(&self) -> Option<i64> {
        self.max_requests.filter(|limit| {
            i128::from(self.gate.completed.load(Ordering::Acquire)) >= i128::from(*limit)
        })
    }
}
