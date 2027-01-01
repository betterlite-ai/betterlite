use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use tokio::sync::OnceCell;

use super::{Endpoint, StoreContext, VectorStoreExecutor, VectorStoreRouter, reraised, text};
use crate::api::vector_search_routes::Stores;
use crate::api::vector_search_routes::leg::leg_arguments;
use crate::api::vector_search_routes::processing::invoke;
use crate::api::vector_search_routes::sdk::Pending;
use crate::api::vector_store_routes::executor::{Action, StoreRuntime, execute};
use crate::messages_call::plan::route_input;
use crate::pre_call::route_type::RouteType;

impl StoreContext {
    pub(in crate::api) fn new(caller: &UserAPIKeyAuth, logging: &Arc<Mutex<LoggingState>>) -> Self {
        Self {
            caller: Arc::new(caller.clone()),
            logging: LoggingHandle {
                state: Arc::clone(logging),
                correlation: Arc::default(),
                deferred: Arc::default(),
            },
        }
    }
}

// the proxy router, or an update's user router, over the data the pre-call returned
pub(in crate::api) async fn route_store(
    router: &dyn VectorStoreRouter,
    action: Action,
    context: StoreContext,
    prepared: &Object,
    fields: &Object,
) -> Option<Result<Json, GenericError>> {
    let name = <&str>::from(RouteType::from(action));
    let input = route_input(name, prepared, auth_is_proxy_admin(&context.caller), None);
    let data = fields.clone();
    match action {
        Action::Retrieve => router.retrieve(data, &input, context).await,
        Action::List => router.list(data, &input, context).await,
        Action::Update => router.update(data, &input, context).await,
        Action::Delete => router.delete(data, &input, context).await,
    }
}

impl VectorStoreExecutor {
    // function_setup's logging object for kwargs that carry none, under the call id the route gave the request
    pub(super) fn logging(
        &self,
        request: &GenericRequest,
    ) -> Result<LoggingState, LoggingStateError> {
        let call_id = text(&request.args, "litellm_call_id").map_or_else(
            || (self.server.executor.next_id)().to_string(),
            str::to_owned,
        );
        let model = text(&request.args, "model").unwrap_or_default();
        let redactor = &self.server.executor.redactor;
        logging_state(redactor, &request.call_type, model, &call_id, &request.args)
    }

    pub(super) async fn run(
        &self,
        stores: &Stores,
        arguments: JsonValue,
        mut logging: LoggingState,
    ) -> Result<Json, GenericError> {
        let server = self.server.as_ref();
        let redactor = &server.executor.redactor;
        match self.route {
            Endpoint::SearchCreate(route) => {
                let (args, provider) = leg_arguments(arguments)?;
                Box::pin(invoke(server, stores, route, args, &mut logging))
                    .await
                    .map_err(|error| reraised(&error, redactor, &provider))
            }
            Endpoint::Store(action) => {
                let failure = OnceCell::new();
                let source = Pending {
                    server,
                    pool: &stores.clients,
                    failure: &failure,
                    studio_create: None,
                    verify: None,
                };
                let runtime = StoreRuntime { server, stores };
                let result = execute(runtime, source, action, arguments, logging).await;
                failure
                    .into_inner()
                    .map_or(result, |error| Err(reraised(&error, redactor, "")))
            }
        }
    }
}
