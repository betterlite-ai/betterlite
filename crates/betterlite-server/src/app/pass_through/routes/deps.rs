pub mod adapters;
pub mod config;
pub mod failure;
pub mod handler;
pub mod logging;
pub mod pool;
pub(crate) mod publication;
mod resolution;
pub mod runtime;
pub mod writes;

use std::collections::BTreeMap;
use std::num::ParseFloatError;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::task::{Context, Poll};

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::Extensions;
use axum::response::Response;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_bedrock::aws_endpoints::error::AwsEndpointError;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_config::types::Config;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::worker::WorkerError;
use betterlite_models::source::CatalogStore;
use betterlite_redact::error::RedactionError;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_base::middleware::budget_release::ReservationReleaser as _;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_ops::server_registries::PassThroughState as Registries;
use betterlite_server_passthrough::passthrough_openai_routes::socket::WebSocketRelayPort;
use http_body::{Body as _, Frame, SizeHint};
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

use self::adapters::handler_routes;
use self::handler::{Collaborators, handler};
use self::runtime::shared_runtime;
use super::sockets::SocketPorts;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::vector_files::mount::tables::ProviderEndpointTables;
use crate::app::pass_through::llm_pipeline::LlmPipelinePorts;
use crate::app::pass_through::ports::{PassThroughPorts, PortInputs};
use crate::budget_services::BudgetReleaser;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::{HandlerRoutes, PassThroughRoutes};
use crate::server::ServerError;
use crate::server::error::ChatCallsError;
use crate::server::logging_start::SuccessInputsError;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub enum DepsError {
    #[error("the cost service did not build, so nothing can price a pass-through call")]
    CostService,
    #[error("the logging pipeline did not start")]
    Logging(#[source] Box<ServerError>),
    #[error("the chat calls and their tokenizer could not be built")]
    ChatCalls(#[source] Box<ChatCallsError>),
    #[error("the bundled tokenizer vocabulary could not be loaded")]
    Tokenizer,
    #[error("the stream logging worker did not start")]
    Worker(#[source] Box<WorkerError>),
    #[error("MAX_TIME_TO_CLEAR_QUEUE is not a number")]
    ClearQueue(#[source] ParseFloatError),
    #[error("the failure logging runtime could not be built")]
    Failure(#[source] Box<SuccessInputsError>),
    #[error("the LLM pass-through pipeline could not be built")]
    Pipeline(#[source] Box<RouterCallsError>),
    #[error("the STS client settings are invalid")]
    Sts(#[source] Box<AwsEndpointError>),
    #[error("the TLS policy could not be resolved")]
    Tls(#[source] Box<TlsPolicyError>),
    #[error("the secret redactor could not be compiled")]
    Redaction(#[source] Box<RedactionError>),
}

pub struct PassThroughState {
    pub routes: Arc<RequestRoutes>,
    pub ports: PassThroughPorts,
    pub sockets: Arc<SocketPorts>,
    pub relay: Arc<dyn WebSocketRelayPort>,
    pub registries: Arc<Registries>,
    pub pipeline: LlmPipelinePorts,
    pub config: Arc<Config>,
    pub secrets: Arc<SecretLookup>,
    pub environment: Arc<BTreeMap<String, String>>,
    pub tls: TlsPolicy,
    pub model_cost: Arc<CatalogStore>,
}

impl PassThroughState {
    pub fn new(state: &Arc<ServerState>) -> Result<Self, DepsError> {
        let shared = &state.shared;
        let routes = Arc::new(RequestRoutes {
            server: Arc::clone(state),
            parts: Collaborators::new(state)?,
        });
        let limits = state.config.sections.admission_control.limits;
        let capacity = limits.map_or(1024, |limit| limit.max_in_flight_requests);
        let sockets = Arc::new(SocketPorts {
            capacity: Arc::new(Semaphore::new(capacity.min(Semaphore::MAX_PERMITS))),
            routes: Arc::clone(&routes),
            sessions: Arc::default(),
        });
        let inputs = PortInputs {
            routes: Arc::<RequestRoutes>::clone(&routes),
            tasks: shared.http.tracker.clone(),
            tables: Arc::new(ProviderEndpointTables),
        };
        Ok(Self {
            tls: TlsPolicy::resolve(&state.config, &shared.environment, None)
                .map_err(|error| DepsError::Tls(Box::new(error)))?,
            ports: PassThroughPorts::new(state, inputs),
            pipeline: LlmPipelinePorts::new(state)
                .map_err(|error| DepsError::Pipeline(Box::new(error)))?,
            relay: Arc::<SocketPorts>::clone(&sockets),
            sockets,
            registries: Arc::clone(&shared.config_sync.pass_through),
            config: Arc::new(state.config.clone()),
            secrets: Arc::clone(&shared.secrets),
            environment: Arc::new(shared.environment.clone()),
            model_cost: Arc::clone(&shared.model_cost),
            routes,
        })
    }
}

pub struct RequestRoutes {
    pub server: Arc<ServerState>,
    pub parts: Collaborators,
}

impl RequestRoutes {
    pub fn bound(
        &self,
        extensions: &Extensions,
    ) -> Result<(HandlerRoutes, HeldReservation), Box<ProxyException>> {
        let runtime =
            shared_runtime(&self.server).map_err(|error| adapters::internal(&error.to_string()))?;
        let held = HeldReservation::take(extensions, &self.server);
        let binder = runtime.binder(held.handle.clone());
        let built = handler(&self.server, &runtime, &self.parts, binder);
        Ok((handler_routes(&self.server, &Arc::new(built)), held))
    }
}

#[async_trait]
impl PassThroughRoutes for RequestRoutes {
    #[cfg_attr(test, mutants::skip)]
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        let (routes, held) = self.bound(call.request.extensions())?;
        let response = routes.call_route(params, call).await?;
        Ok(held.attach(response))
    }
}

pub struct HeldReservation {
    pub handle: Option<ReservationHandle>,
    pub releaser: Arc<BudgetReleaser>,
    pub tasks: TaskTracker,
}

impl HeldReservation {
    #[must_use]
    pub fn take(extensions: &Extensions, server: &ServerState) -> Self {
        let slot = extensions.get::<ReservationSlot<ReservationHandle>>();
        let handle =
            slot.and_then(|held| held.0.lock().unwrap_or_else(PoisonError::into_inner).take());
        Self {
            handle,
            releaser: server.shared.budget.releaser(),
            tasks: server.shared.http.tracker.clone(),
        }
    }

    #[must_use]
    pub fn attach(self, response: Response) -> Response {
        if self.handle.is_none() {
            return response;
        }
        response.map(|body| Body::new(HeldBody { body, held: self }))
    }
}

pub struct HeldBody {
    pub body: Body,
    pub held: HeldReservation,
}

impl http_body::Body for HeldBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.get_mut().body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for HeldReservation {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let releaser = Arc::clone(&self.releaser);
            let release = async move {
                if let Err(error) = releaser.release(&handle).await {
                    tracing::error!(%error, "releasing the pass-through budget reservation failed");
                }
            };
            drop(self.tasks.spawn(release));
        }
    }
}
