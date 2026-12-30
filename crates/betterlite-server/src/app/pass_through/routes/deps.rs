pub mod adapters;
pub mod config;
pub mod failure;
pub mod handler;
pub mod logging;
pub mod pool;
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
use http_body::{Body as _, Frame, SizeHint};
use thiserror::Error;
use tokio_util::task::TaskTracker;

use self::adapters::handler_routes;
use self::handler::{Collaborators, handler};
use self::runtime::shared_runtime;
use super::sockets::AxumSocketServe;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::vector_files::mount::tables::ProviderEndpointTables;
use crate::app::pass_through::llm_pipeline::LlmPipelinePorts;
use crate::app::pass_through::ports::{PassThroughPorts, PortInputs};
use crate::budget_services::BudgetReleaser;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::{HandlerRoutes, PassThroughRoutes};
use crate::passthrough_runtime::PassThroughRuntime;
use crate::server::ServerError;
use crate::server::error::ChatCallsError;
use crate::server::logging_start::SuccessInputsError;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub enum DepsError {
    #[error(
        "the cost service slot holds its build error, so nothing can price a pass-through call"
    )]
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

// What every pass-through family reads; the stateful values come from Shared, the rest hold none of their own.
pub struct PassThroughState {
    pub runtime: Arc<PassThroughRuntime>,
    pub routes: Arc<RequestRoutes>,
    pub ports: PassThroughPorts,
    pub sockets: Arc<AxumSocketServe>,
    // B3602's credential router, B1302's Vertex tokens and B3614's route table, one per process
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
        let runtime = shared_runtime(state)?;
        let routes = Arc::new(RequestRoutes {
            server: Arc::clone(state),
            runtime: Arc::clone(&runtime),
            parts: Collaborators::new(state)?,
        });
        let factory: Arc<dyn PassThroughRoutes> = Arc::<RequestRoutes>::clone(&routes);
        let inputs = PortInputs {
            routes: factory,
            tasks: shared.http.tracker.clone(),
            tables: Arc::new(ProviderEndpointTables),
        };
        let tls = TlsPolicy::resolve(&state.config, &shared.environment, None)
            .map_err(|error| DepsError::Tls(Box::new(error)))?;
        Ok(Self {
            ports: PassThroughPorts::new(state, inputs),
            pipeline: LlmPipelinePorts::new(state)
                .map_err(|error| DepsError::Pipeline(Box::new(error)))?,
            sockets: Arc::new(AxumSocketServe),
            registries: Arc::clone(&shared.config_sync.pass_through),
            config: Arc::new(state.config.clone()),
            secrets: Arc::clone(&shared.secrets),
            environment: Arc::new(shared.environment.clone()),
            model_cost: Arc::clone(&shared.model_cost),
            runtime,
            routes,
            tls,
        })
    }
}

// B3615's factory over a handler built for each call from the calling request's reservation
pub struct RequestRoutes {
    pub server: Arc<ServerState>,
    pub runtime: Arc<PassThroughRuntime>,
    pub parts: Collaborators,
}

impl RequestRoutes {
    // the reservation leaves the release layer's slot, so it settles when the reply ends rather than when its headers go out
    #[must_use]
    pub fn bound(&self, extensions: &Extensions) -> (HandlerRoutes, HeldReservation) {
        let slot = extensions.get::<ReservationSlot<ReservationHandle>>();
        let taken =
            slot.and_then(|held| held.0.lock().unwrap_or_else(PoisonError::into_inner).take());
        let binder = self.runtime.binder(taken.clone());
        let built = handler(&self.server, &self.runtime, &self.parts, binder);
        let held = HeldReservation {
            handle: taken,
            releaser: self.server.shared.budget.releaser(),
            tasks: self.server.shared.http.tracker.clone(),
        };
        (handler_routes(&self.server, &Arc::new(built)), held)
    }
}

#[async_trait]
impl PassThroughRoutes for RequestRoutes {
    // a call is a whole upstream exchange; what this adds is bound() and attach(), and each has its own test
    #[cfg_attr(test, mutants::skip)]
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        let (routes, held) = self.bound(call.request.extensions());
        let response = routes.call_route(params, call).await?;
        Ok(held.attach(response))
    }
}

// release_unbound_budget_reservation once the reply is sent: dropped with its body, it releases unless a callback bound it
pub struct HeldReservation {
    pub handle: Option<ReservationHandle>,
    pub releaser: Arc<BudgetReleaser>,
    pub tasks: TaskTracker,
}

impl HeldReservation {
    #[must_use]
    pub fn attach(self, response: Response) -> Response {
        if self.handle.is_none() {
            return response;
        }
        response.map(|body| Body::new(HeldBody { body, held: self }))
    }
}

// the reply's own body with the reservation beside it, so its size and end still reach the gzip layer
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
        let Some(handle) = self.handle.take() else {
            return;
        };
        let releaser = Arc::clone(&self.releaser);
        let release = async move {
            if let Err(error) = releaser.release(&handle).await {
                tracing::error!(%error, "releasing the pass-through budget reservation failed");
            }
        };
        drop(self.tasks.spawn(release));
    }
}
