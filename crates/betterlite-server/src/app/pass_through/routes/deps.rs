pub mod adapters;
pub mod config;
pub mod failure;
pub mod handler;
pub mod logging;
pub mod pool;
pub mod runtime;
pub mod writes;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use axum::http::Extensions;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_bedrock::aws_endpoints::error::AwsEndpointError;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_config::types::Config;
use betterlite_logging::worker::WorkerError;
use betterlite_models::source::CatalogStore;
use betterlite_redact::error::RedactionError;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_ops::server_registries::PassThroughState as Registries;
use thiserror::Error;

use self::adapters::handler_routes;
use self::handler::{Collaborators, handler};
use self::runtime::shared_runtime;
use super::sockets::AxumSocketServe;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::vector_files::mount::tables::ProviderEndpointTables;
use crate::app::pass_through::llm_pipeline::LlmPipelinePorts;
use crate::app::pass_through::ports::{PassThroughPorts, PortInputs};
use crate::pass_through_lifecycle::handler::PassThroughHandler;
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
    pub handler: Arc<PassThroughHandler>,
    pub routes: Arc<HandlerRoutes>,
    pub ports: PassThroughPorts,
    pub sockets: Arc<AxumSocketServe>,
    // what a request's own handler and relay are built from
    pub server: Arc<ServerState>,
    pub parts: Collaborators,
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
        let parts = Collaborators::new(state)?;
        // the family helpers build their routes once, before any request carries a reservation
        let handler = Arc::new(handler(state, &runtime, &parts, runtime.binder(None)));
        let routes = Arc::new(handler_routes(state, &handler));
        let factory: Arc<dyn PassThroughRoutes> = Arc::<HandlerRoutes>::clone(&routes);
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
            server: Arc::clone(state),
            runtime,
            handler,
            routes,
            parts,
            tls,
        })
    }

    // B3613's handler for one request; its binder marks the reservation key auth stamped, so a queued callback keeps it
    #[must_use]
    pub fn request_handler(&self, extensions: &Extensions) -> PassThroughHandler {
        let slot = extensions.get::<ReservationSlot<ReservationHandle>>();
        let reservation = slot.and_then(|held| {
            held.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        });
        let binder = self.runtime.binder(reservation);
        handler(&self.server, &self.runtime, &self.parts, binder)
    }
}
