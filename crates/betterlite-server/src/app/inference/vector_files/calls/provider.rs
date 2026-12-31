use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_core::api::vector_file_http_read::service::{ReadRequest, ReadTransport};
use betterlite_core::api::vector_file_read::service::log::ReadLog;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service::{
    ClientSource, WriteRequest, WriteTransport,
};
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_logging::logging_state::LoggingState;
use betterlite_redact::secret::Redactor;
use betterlite_vertex::genai::session::logging_env;
use thiserror::Error;
use tokio::sync::{AcquireError, OnceCell, Semaphore};
use tokio::task::JoinError;
use tokio::time::{Instant, error::Elapsed, timeout};

use crate::state::ServerState;

pub(super) struct Clients {
    default: ProxiedClient,
    verified: Option<Alternate>,
    unverified: Option<Alternate>,
}

struct Alternate {
    policy: Result<TlsPolicy, Arc<TlsPolicyError>>,
    slots: Arc<Semaphore>,
    client: OnceCell<ProxiedClient>,
}

#[derive(Debug, Error)]
pub(super) enum SetupError {
    #[error("the alternate TLS policy is invalid: {0}")]
    Policy(#[source] Arc<TlsPolicyError>),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error(transparent)]
    Busy(#[from] AcquireError),
    #[error(transparent)]
    Join(#[from] JoinError),
    #[error(transparent)]
    Timeout(#[from] Elapsed),
}

impl Clients {
    pub(super) fn new(state: &ServerState) -> Self {
        let env = &state.shared.environment;
        let default = TlsPolicy::resolve(&state.config, env, None);
        let slots = Arc::new(Semaphore::new(2));
        let alternate = |verify| {
            let policy = TlsPolicy::resolve(&state.config, env, Some(verify));
            if let Ok(base) = &default
                && policy.as_ref().is_ok_and(|value| value == base)
            {
                return None;
            }
            Some(Alternate {
                policy: policy.map_err(Arc::new),
                slots: Arc::clone(&slots),
                client: OnceCell::new(),
            })
        };
        Self {
            default: state.shared.client.clone(),
            verified: alternate(true),
            unverified: alternate(false),
        }
    }
}

impl Alternate {
    async fn build(&self, base: &ProxiedClient) -> Result<ProxiedClient, SetupError> {
        let tls = self
            .policy
            .as_ref()
            .map_err(|error| SetupError::Policy(Arc::clone(error)))?
            .clone();
        let policy = Arc::clone(&base.policy);
        let limits = base.limits;
        // The job retains its slot even when the caller times out during certificate loading.
        let permit = Arc::clone(&self.slots).acquire_owned().await?;
        let mut client = base
            .tracker
            .spawn_blocking(move || {
                let builder = apply_policy(base_builder(), &tls)?;
                let result = ProxiedClient::build(builder, &policy, limits).map_err(TlsError::Http);
                drop(permit);
                result
            })
            .await??;
        client.tracker = base.tracker.clone();
        client.network_mock = base.network_mock;
        Ok(client)
    }
}

pub(super) struct Source<'call> {
    pub(super) pool: &'call Clients,
    pub(super) failure: &'call OnceCell<SetupError>,
}

pub(super) struct Pending<'call> {
    base: &'call ProxiedClient,
    alternate: Option<&'call Alternate>,
    failure: &'call OnceCell<SetupError>,
}

impl<'call> ClientSource for Source<'call> {
    type Client = Pending<'call>;

    fn client(&self, ssl_verify: Option<bool>) -> Result<Self::Client, ClientError> {
        let alternate = match ssl_verify {
            None => None,
            Some(true) => self.pool.verified.as_ref(),
            Some(false) => self.pool.unverified.as_ref(),
        };
        Ok(Pending {
            base: &self.pool.default,
            alternate,
            failure: self.failure,
        })
    }
}

impl Pending<'_> {
    pub(super) async fn select(
        &self,
        remaining: &mut Option<Duration>,
    ) -> Result<&ProxiedClient, SetupError> {
        let Some(alternate) = self.alternate else {
            return Ok(self.base);
        };
        let start = Instant::now();
        let limit = remaining.unwrap_or(self.base.limits.read_timeout);
        let pending = alternate
            .client
            .get_or_try_init(|| alternate.build(self.base));
        let selected = timeout(limit, pending).await??;
        *remaining = Some(limit.saturating_sub(start.elapsed()));
        Ok(selected)
    }
}

impl ReadTransport for Pending<'_> {
    async fn send(&self, request: ReadRequest) -> Result<UpstreamResponse, TransportError> {
        let wire = WriteRequest {
            method: request.method,
            url: request.url,
            query: request.query,
            headers: request.headers,
            body: RequestBody::Empty,
            timeout: request.timeout,
        };
        WriteTransport::send(self, wire).await
    }
}

impl WriteTransport for Pending<'_> {
    fn default_timeout(&self) -> Duration {
        self.base.limits.read_timeout
    }

    async fn send(&self, mut request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        let client = self.select(&mut request.timeout).await.map_err(|error| {
            drop(self.failure.set(error));
            TransportError::Closed
        })?;
        WriteTransport::send(client, request).await
    }
}

#[derive(Clone, Copy)]
pub(super) struct SharedLog<'call> {
    pub(super) state: &'call Mutex<LoggingState>,
    pub(super) redactor: &'call Redactor,
}

impl ReadLog for SharedLog<'_> {
    fn with_log<Output, Record>(&mut self, record: Record) -> Output
    where
        Record: FnOnce(&mut LogContext<'_, '_>) -> Output,
    {
        let env = logging_env(self.redactor, &TracingSink);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        record(&mut LogContext {
            state: &mut state,
            env: &env,
        })
    }
}
