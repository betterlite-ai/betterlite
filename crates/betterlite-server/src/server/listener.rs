pub(crate) mod gate;
mod tests;
mod tls;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hyper_util::rt::TokioExecutor;
use hyper_util::server::conn::auto::Builder;
use rand::RngExt as _;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError, SysRng};
use rustls::pki_types::pem;
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio::task::JoinError;
use tokio_rustls::TlsAcceptor;
use tokio_util::task::TaskTracker;

use self::gate::Gate;
use super::MAX_CONNECTIONS;
use super::connections::configure_connection_builder;
use crate::admission_control::in_flight::InFlightRequests;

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
    #[error("TLS setup task failed: {0}")]
    Task(#[from] JoinError),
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

impl RequestLimit {
    fn draw(self, random: &mut StdRng) -> i128 {
        // The sum of the signed limit and the unsigned jitter can exceed both ranges.
        let base = i128::from(self.limit);
        let jitter = i128::from(random.random_range(0..=self.jitter));
        base.saturating_add(jitter)
    }
}

#[derive(Clone)]
pub(crate) struct Listening {
    pub(crate) builder: Builder<TokioExecutor>,
    pub(crate) tls: Option<TlsAcceptor>,
    pub(crate) gate: Arc<Gate>,
}

impl Listening {
    pub(crate) async fn prepare(
        options: &ListenerOptions,
        in_flight: Arc<InFlightRequests>,
    ) -> Result<Self, ListenerError> {
        let tls = if let Some(files) = options.tls.clone() {
            let loading = TaskTracker::new();
            Some(
                loading
                    .spawn_blocking(move || tls::acceptor(&files))
                    .await??,
            )
        } else {
            None
        };
        let max_requests = match options.max_requests {
            Some(requests) => Some(requests.draw(&mut StdRng::try_from_rng(&mut SysRng)?)),
            None => None,
        };
        let gate = Gate {
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            completed: AtomicU64::new(0),
            limit: options.limit_concurrency,
            max_requests,
            in_flight,
        };
        Ok(Self {
            builder: configure_connection_builder(options),
            tls,
            gate: Arc::new(gate),
        })
    }

    pub(crate) fn limit_reached(&self) -> Option<i128> {
        self.gate
            .max_requests
            .filter(|limit| i128::from(self.gate.completed.load(Ordering::Acquire)) >= *limit)
    }
}
