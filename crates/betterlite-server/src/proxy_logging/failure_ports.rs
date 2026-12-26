pub mod deployments;
pub mod details;
pub mod dispatch;
pub mod factory;
pub mod facts;
pub mod json;
pub mod logging;
pub mod route_call_types;
pub mod runtime;
pub mod token_counter;

pub(crate) mod tests;

use std::sync::Arc;

use betterlite_core::routes::RouteMetadataError;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::runtime::runtime_counter;
use thiserror::Error;
use uuid::Uuid;

use self::deployments::RouterDeployments;
use self::factory::StateLoggingFactory;
use self::route_call_types::CatalogRouteCallTypes;
use self::runtime::failure_runtime;
use self::token_counter::TokenizerFailureCounter;
use crate::failure_hook::hook::FailureHook;
use crate::server::logging_start::SuccessInputsError;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub enum FailurePortsError {
    #[error("the failure alerts are not installed yet, so the failure hook has no ProxyAlerts")]
    NoAlerts,
    #[error("the failure hook's token counter could not be built: {source}")]
    // CountError is large, and this error rides inside HooksServiceError and the startup error
    Counter {
        #[source]
        source: Box<CountError>,
    },
    #[error("the pinned route metadata catalog does not parse: {source}")]
    Catalog {
        #[source]
        source: RouteMetadataError,
    },
    #[error(transparent)]
    Payload(#[from] SuccessInputsError),
}

#[derive(Clone, Copy)]
pub struct FailureHookInputs<'state> {
    pub state: &'state ServerState,
}

// LiteLLM's ProxyLogging.post_call_failure_hook over the server's one alerts object, router, counter and registry
pub fn failure_hook(inputs: FailureHookInputs<'_>) -> Result<Arc<FailureHook>, FailurePortsError> {
    let state = inputs.state;
    let alerts = state
        .virtual_key_auth
        .central_ports
        .installed_alerts()
        .ok_or(FailurePortsError::NoAlerts)?;
    let client = Arc::new(state.shared.client.clone());
    let counter = runtime_counter(
        &state.config,
        &client,
        &state.shared.model_cost.load().catalog,
    )
    .map_err(|source| FailurePortsError::Counter {
        source: Box::new(source),
    })?;
    let routes =
        RouteCatalog::parse(CATALOG).map_err(|source| FailurePortsError::Catalog { source })?;
    let runtime = Arc::new(failure_runtime(state)?);
    Ok(Arc::new(FailureHook {
        alerts,
        logging_factory: Arc::new(StateLoggingFactory { runtime }),
        token_counter: Arc::new(TokenizerFailureCounter {
            counter: TokenizerCounter {
                counter: Arc::new(counter),
            },
        }),
        deployments: Arc::new(RouterDeployments::new(state)),
        route_call_types: Arc::new(CatalogRouteCallTypes { catalog: routes }),
        new_call_id: Arc::new(|| Uuid::new_v4().to_string()),
        log_client_error_tracebacks: state
            .config
            .sections
            .auth_errors
            .log_client_error_tracebacks,
    }))
}
