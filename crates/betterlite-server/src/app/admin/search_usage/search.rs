use std::error::Error as StdError;
use std::sync::Arc;

use betterlite_config::tls::TlsPolicy;
use betterlite_context::core_settings::CoreSettings;
use betterlite_core::api::search_providers::registry::SearchRegistry;
use betterlite_core::api::search_providers::registry::error::SearchConfigError;
use betterlite_core::search::call_log::logging_state;
use betterlite_core::search::error::SearchFailure;
use betterlite_core::search::{SearchRequest, SearchServices, SearchTransport, asearch};
use betterlite_error::error::class_message;
use betterlite_error::error::exception_name::exception_name;
use betterlite_http::proxy::pool::ClientPool;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_openai::search::records::SearchResponse;
use betterlite_server_mcp::search_tool_routes::state::{
    ConnectionFailure, ConnectionSearch, PortFuture,
};
use betterlite_vertex::genai::session::logging_env;
use thiserror::Error;

use crate::state::ServerState;

// a TLS, timeout or logging setup failure comes before any LiteLLM call, so it names the base exception
const SETUP_ERROR_TYPE: &str = "Exception";

// str(e) of the exception asearch raised, with the search failure behind it
#[derive(Debug, Error)]
#[error("{message}")]
struct RaisedSearch {
    message: String,
    #[source]
    failure: SearchFailure<SearchConfigError>,
}

// litellm.asearch with the proxy's environment, TLS policy, outbound proxy and request timeout
pub(super) struct ProviderSearch {
    pub(super) state: Arc<ServerState>,
    pub(super) pool: ClientPool,
}

impl ProviderSearch {
    async fn answer(&self, request: SearchRequest) -> Result<SearchResponse, ConnectionFailure> {
        let state = &self.state;
        let shared = &state.shared;
        let tls =
            TlsPolicy::resolve(&state.config, &shared.environment, None).map_err(setup_failure)?;
        let core = CoreSettings::load(&state.config, &shared.environment).map_err(setup_failure)?;
        let redactor = &state.executor.redactor;
        let mut logging =
            logging_state(&request.search_provider, redactor).map_err(setup_failure)?;
        let env = logging_env(redactor, &TracingSink);
        let mut log = LogContext {
            state: &mut logging,
            env: &env,
        };
        let registry = SearchRegistry {
            environment: &shared.environment,
        };
        let services = SearchServices {
            lookup: &registry,
            transport: SearchTransport {
                pool: &self.pool,
                tls: &tls,
                proxy: &shared.http.policy,
                core: &core,
                network_mock: shared.http.network_mock,
            },
        };
        Box::pin(asearch(&request, &services, &mut log))
            .await
            .map_err(|failure| ConnectionFailure {
                error_type: exception_name(&failure.class),
                source: Box::new(RaisedSearch {
                    message: class_message(&failure.class),
                    failure,
                }),
            })
    }
}

impl ConnectionSearch for ProviderSearch {
    fn search(&self, request: SearchRequest) -> PortFuture<'_, SearchResponse, ConnectionFailure> {
        Box::pin(self.answer(request))
    }
}

fn setup_failure<Failure>(error: Failure) -> ConnectionFailure
where
    Failure: StdError + Send + Sync + 'static,
{
    ConnectionFailure {
        error_type: SETUP_ERROR_TYPE,
        source: Box::new(error),
    }
}
