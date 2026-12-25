pub mod error;
pub mod failure;
pub mod handler;
pub mod logging;
pub mod pool;
pub mod runtime;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::Config;
use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_vertex::token_cache::CredentialCache;

use self::error::PassThroughStateError;
use self::handler::shared_handler;
use self::logging::PassThroughLogs;
use self::runtime::shared_runtime;
use super::sockets::AxumSocketServe;
use crate::app::inference::vector_files::mount::tables::ProviderEndpointTables;
use crate::app::pass_through::configured::ConfiguredDispatch;
use crate::app::pass_through::llm_pipeline::LlmPipelinePorts;
use crate::app::pass_through::ports::logging::HooksAdapter;
use crate::app::pass_through::ports::{PassThroughPorts, PortInputs};
use crate::app::pass_through::sockets::upstream::TungsteniteConnector;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::pass_through_lifecycle::handler::PassThroughHandler;
use crate::pass_through_lifecycle::request_prep::types::ProxyHooks;
use crate::pass_through_lifecycle::websocket::{WebSocketDeps, WebSocketRelay};
use crate::passthrough::route_registration::SharedPassThroughRoutes;
use crate::passthrough_route_factory::UrlEndpoints;
use crate::passthrough_route_factory::sse::FirstByteSse;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::passthrough_runtime::PassThroughRuntime;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

// Everything a family mount reads, so no family file touches Shared; the three process values come from Shared.config_sync.pass_through
pub struct PassThroughState {
    pub runtime: Arc<PassThroughRuntime>,
    pub handler: Arc<PassThroughHandler>,
    pub ports: PassThroughPorts,
    pub websocket: Arc<WebSocketRelay>,
    pub sockets: Arc<AxumSocketServe>,
    // create_pass_through_route for the families, whose provider URLs always take the URL branch
    pub endpoints: Arc<dyn PassThroughRoutes>,
    pub dispatch: ConfiguredDispatch,
    pub llm: LlmPipelinePorts,
    pub credentials: Arc<SharedEndpointRouter>,
    pub vertex_tokens: Arc<CredentialCache>,
    pub routes: SharedPassThroughRoutes,
    pub config: Config,
    pub secrets: Arc<SecretLookup>,
    pub environment: Arc<BTreeMap<String, String>>,
    pub tls: TlsPolicy,
}

// The process values the per-mount ones are built over: the logging wiring, the runtime, the handler and its hooks
struct Built {
    wiring: Arc<LoggingWiring>,
    runtime: Arc<PassThroughRuntime>,
    handler: Arc<PassThroughHandler>,
    hooks: Arc<dyn ProxyHooks>,
}

impl PassThroughState {
    pub fn new(state: &Arc<ServerState>) -> Result<Self, PassThroughStateError> {
        let shared = &state.shared;
        let process = &shared.config_sync.pass_through;
        let credentials = shared_credentials(state);
        let built = built(state, &credentials)?;
        let keepalive = &state.config.sections.assistant_keepalive;
        let urls = UrlEndpoints {
            relay: Arc::<PassThroughHandler>::clone(&built.handler),
            sse: Arc::new(FirstByteSse),
            // ast-grep-ignore: no-long-names - the config field retains the LiteLLM setting name
            ping_interval_seconds: keepalive.sse_keepalive_ping_interval_seconds.clone(),
        };
        let endpoints: Arc<dyn PassThroughRoutes> = Arc::new(urls.clone());
        Ok(Self {
            websocket: Arc::new(websocket_relay(state, &built)?),
            ports: ports(state, Arc::clone(&endpoints)),
            sockets: Arc::new(AxumSocketServe),
            endpoints,
            dispatch: ConfiguredDispatch {
                builder: Arc::new(urls),
                routes: Arc::clone(&process.routes),
            },
            llm: LlmPipelinePorts::new(state)
                .map_err(|source| PassThroughStateError::Pipeline { source })?,
            credentials,
            vertex_tokens: Arc::clone(&process.vertex_tokens),
            routes: Arc::clone(&process.routes),
            config: state.config.clone(),
            secrets: Arc::clone(&shared.secrets),
            environment: Arc::new(shared.environment.clone()),
            tls: TlsPolicy::resolve(&state.config, &shared.environment, None)
                .map_err(|source| PassThroughStateError::Tls { source })?,
            runtime: built.runtime,
            handler: built.handler,
        })
    }
}

// The logging wiring, B8931's runtime and B3613's handler, each read from its Shared slot once the first mount filled it
fn built(
    state: &Arc<ServerState>,
    credentials: &Arc<SharedEndpointRouter>,
) -> Result<Built, PassThroughStateError> {
    let wiring = Slot::wiring(state).map_err(|source| PassThroughStateError::Logging {
        source: Box::new(source),
    })?;
    let runtime = shared_runtime(state, &wiring, credentials)?;
    let hooks: Arc<dyn ProxyHooks> = Arc::new(HooksAdapter {
        logging: Arc::clone(&state.shared.proxy_logging),
    });
    let handler = shared_handler(state, &runtime, &wiring, Arc::clone(&hooks))?;
    Ok(Built {
        wiring,
        runtime,
        handler,
        hooks,
    })
}

// B8641's adapters over the process credential lock, the families' route factory and the server's task tracker
fn ports(state: &Arc<ServerState>, endpoints: Arc<dyn PassThroughRoutes>) -> PassThroughPorts {
    let shared = &state.shared;
    let inputs = PortInputs {
        credentials: Arc::clone(&shared.config_sync.pass_through.credentials),
        routes: endpoints,
        tasks: shared.http.tracker.clone(),
        tables: Arc::new(ProviderEndpointTables),
    };
    PassThroughPorts::new(state, inputs)
}

// B3612's relay over the runtime's success completion and stream queue, dialing upstream through the server's proxy policy
fn websocket_relay(
    state: &ServerState,
    built: &Built,
) -> Result<WebSocketRelay, PassThroughStateError> {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|source| PassThroughStateError::Redactor { source })?;
    Ok(WebSocketRelay::new(WebSocketDeps {
        hooks: Arc::clone(&built.hooks),
        logs: Arc::new(PassThroughLogs {
            success: Arc::clone(&built.wiring.success),
            redactor: Arc::new(redactor),
        }),
        worker: Arc::clone(&built.runtime.streaming.queue),
        completion: Arc::clone(&built.runtime.completion),
        binder: built.runtime.binder(None),
        connector: Arc::new(TungsteniteConnector {
            proxy: Arc::clone(&state.shared.client.policy),
        }),
    }))
}

// B3602's router is one per process: every family reads the lock B10377 keeps in Shared, with the router's own live secrets
#[must_use]
pub fn shared_credentials(state: &ServerState) -> Arc<SharedEndpointRouter> {
    let router = Arc::clone(&state.shared.config_sync.pass_through.credentials);
    let secrets = router
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .secrets
        .clone();
    Arc::new(SharedEndpointRouter { router, secrets })
}
