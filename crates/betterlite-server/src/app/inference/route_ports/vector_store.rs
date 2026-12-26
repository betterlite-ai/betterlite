use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_synthetic_events::python_value::has_content;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;

use crate::api::vector_search_routes::router_port::{
    SEARCH, VectorStoreRouter, vector_store_executors,
};
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::router_calls;
use crate::pre_call::route_type::RouteType;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

const CUSTOM_LLM_PROVIDER: &str = "custom_llm_provider";
const MODEL: &str = "model";

// the vector store routes over the router's calls, built once when the routes are; a failed build answers every routed call
struct RouterVectorStores {
    calls: Result<VectorCalls, Arc<RouterCallsError>>,
    // the proxy's llm_router slot, read on every call, since the database sync may fill it after startup
    router: Arc<RouterHandle>,
}

// the generic walk a search with a model takes, B8353's create, and the search callable a search without one calls itself
struct VectorCalls {
    generic: Arc<RouterGeneric>,
    batch: Arc<RouterBatchCalls>,
    search: Arc<dyn GenericCallExecutor>,
}

pub(crate) fn vector_store_router(state: &Arc<ServerState>) -> Arc<dyn VectorStoreRouter> {
    let calls = router_calls(state)
        .and_then(|built| {
            let [(_, search), _] = vector_store_executors(state)?;
            Ok(VectorCalls {
                generic: built.generic,
                batch: built.batch,
                search,
            })
        })
        .map_err(Arc::new);
    Arc::new(RouterVectorStores {
        calls,
        router: Arc::clone(&state.shared.router),
    })
}

#[async_trait]
impl VectorStoreRouter for RouterVectorStores {
    async fn search(&self, data: Object) -> Option<Result<Json, GenericError>> {
        self.router.get()?;
        Some(Box::pin(self.call(RouteType::VectorStoreSearch, data)).await)
    }

    async fn create(&self, data: Object) -> Option<Result<Json, GenericError>> {
        self.router.get()?;
        Some(Box::pin(self.call(RouteType::VectorStoreCreate, data)).await)
    }
}

impl RouterVectorStores {
    // Router.avector_store_create takes the body's model or None; _init_vector_store_api_endpoints sends a search with a model through the generic call with fallbacks and calls the SDK itself without one
    async fn call(&self, route: RouteType, data: Object) -> Result<Json, GenericError> {
        let calls = self
            .calls
            .as_ref()
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let request = provider_request(data)?;
        let outcome = if route == RouteType::VectorStoreCreate {
            let model = create_model(&request)?;
            Box::pin(calls.batch.avector_store_create(model.as_deref(), request)).await?
        } else if request.get(MODEL).is_some_and(has_content) {
            let scope = AttemptScope::default();
            Box::pin(
                calls
                    .generic
                    .dispatch_generic_call_type(SEARCH, request, &scope),
            )
            .await?
        } else {
            let direct = GenericRequest {
                call_type: String::from(SEARCH),
                args: request,
                logging: None,
                caller: None,
            };
            Box::pin(calls.search.call(direct)).await?
        };
        json_answer(outcome)
    }
}

// a null or absent model creates through the SDK directly, and any text picks a deployment of that group
fn create_model(request: &RequestMap) -> Result<Option<String>, GenericError> {
    match request.get(MODEL) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(name)) => Ok(Some(name.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(GenericError::from(FailureCause::Argument {
                key: String::from(MODEL),
                expected: "a string",
            }))
        }
    }
}

// the factory wrapper puts custom_llm_provider back into kwargs only when it is truthy
fn provider_request(data: Object) -> Result<RequestMap, GenericError> {
    let mut request: RequestMap = serde_json::from_value(JsonValue::Object(data))
        .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
    if !request.get(CUSTOM_LLM_PROVIDER).is_some_and(has_content) {
        request.shift_remove(CUSTOM_LLM_PROVIDER);
    }
    Ok(request)
}

// the SDK answers a JSON record, so any other outcome is a router defect the route reports as a failure
fn json_answer(outcome: GenericOutcome) -> Result<Json, GenericError> {
    match outcome {
        GenericOutcome::Json(body) => Ok(body),
        GenericOutcome::Bytes(_) | GenericOutcome::Stream(_) | GenericOutcome::Http(_) => Err(
            GenericError::from(plain_error("the vector store call answered no JSON record")),
        ),
    }
}
