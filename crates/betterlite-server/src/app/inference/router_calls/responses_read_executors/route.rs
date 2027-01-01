use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest};

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::router_routing::user_config::user_config_router;
use crate::app::inference::router_routing::{calls_routing, routed, table_call_type};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::state::ServerState;

// A direct SDK call can supply only the admin decision. HTTP calls also carry the key used for deployment grants.
pub(crate) struct RouteCaller {
    admin: bool,
    key: Option<Arc<UserAPIKeyAuth>>,
}

impl From<bool> for RouteCaller {
    fn from(admin: bool) -> Self {
        Self { admin, key: None }
    }
}

impl From<&UserAPIKeyAuth> for RouteCaller {
    fn from(key: &UserAPIKeyAuth) -> Self {
        Self {
            admin: auth_is_proxy_admin(key),
            key: Some(Arc::new(key.clone())),
        }
    }
}

// route_request for a route the router's call type table owns: llm_router's method when a router is installed, else the SDK function its executor runs
pub(crate) async fn route_request<Auth>(
    state: &Arc<ServerState>,
    route_type: &'static str,
    data: JsonMap,
    auth: Auth,
    logging: Option<&Arc<Mutex<LoggingState>>>,
) -> Result<MessagesOutcome, MessagesCallError>
where
    RouteCaller: From<Auth>,
{
    let caller = RouteCaller::from(auth);
    let calls =
        router_calls(state).map_err(|error| class_failure(&plain_error(&error.to_string())))?;
    let call_type = table_call_type(route_type).unwrap_or(route_type);
    let executor = calls
        .call_types
        .executors
        .executor(call_type)
        .map_err(generic_failure)?;
    let shared = &state.shared;
    // LiteLLM's llm_router is None until a router is installed
    let routing = shared
        .router_views
        .current()
        .is_some()
        .then(|| calls_routing(route_type, Arc::clone(&shared.router), &calls));
    let steps = MessagesCallSteps::new(
        route_type,
        MessagesCallParts {
            dispatch: Arc::new(ExecutorDispatch {
                call_type,
                executor,
            }),
            routing,
            read_through: state.model_read_through.read_through.clone(),
            mock: state.config.sections.mock_testing_params,
            user_model: shared.cli.user_model.clone(),
            user_config: user_config_router(state, caller.key),
        },
    );
    steps.call(data, caller.admin, logging).await
}

// getattr(litellm, route_type)(**data): the direct branch runs the executor the router would have called
struct ExecutorDispatch {
    call_type: &'static str,
    executor: Arc<dyn GenericCallExecutor>,
}

#[async_trait]
impl MessagesDispatch for ExecutorDispatch {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let args: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let request = GenericRequest {
            call_type: self.call_type.to_owned(),
            args,
            logging: logging.map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: None,
        };
        let outcome = self.executor.call(request).await.map_err(generic_failure)?;
        routed(outcome)
    }
}
