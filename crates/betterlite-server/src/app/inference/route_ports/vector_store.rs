use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_types::RouterCallTypes;

use super::blocked_model;
use crate::api::vector_search_routes::router_port::{CREATE, SEARCH, VectorStoreRouter};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::router_routing;
use crate::app::inference::user_router::UserRouterSource;
use crate::messages_call::outcome::MessagesRouting;
use crate::messages_call::plan::{MessagesRoute, MessagesRouteInput, plan_messages_route};
use crate::messages_call::team_model;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

const MODEL: &str = "model";

struct RouterVectorStores {
    calls: Result<VectorCalls, Arc<RouterCallsError>>,
    // The database sync can install a router after the routes are built.
    router: Arc<RouterHandle>,
    // false for a user_config router: LiteLLM hands it the data with no team mapping, block check or specific_deployment
    plans: bool,
}

struct VectorCalls {
    call_types: Arc<RouterCallTypes>,
    batch: Arc<RouterBatchCalls>,
    routing: Arc<dyn MessagesRouting>,
}

// _route_user_config_request's Router(**config): the call runs on the user router's own calls and catalog
pub(crate) async fn user_vector_stores(
    state: &Arc<ServerState>,
    document: JsonValue,
) -> Result<Arc<dyn VectorStoreRouter>, UserConfigRefusal> {
    let read = serde_json::from_value::<Json>(document);
    let user_config = read.map_err(|error| UserConfigRefusal::Invalid {
        message: error.to_string(),
        param: Some("user_config".to_owned()),
    })?;
    let users = UserRouterSource {
        state: Arc::clone(state),
    };
    let user = users.build_for_call(user_config).await?;
    let calls = VectorCalls {
        call_types: Arc::clone(&user.calls.call_types),
        batch: Arc::clone(&user.calls.batch),
        routing: router_routing(
            SEARCH,
            Arc::clone(&user.router),
            Arc::clone(&user.calls.generic),
        ),
    };
    Ok(Arc::new(RouterVectorStores {
        calls: Ok(calls),
        router: user.router,
        plans: false,
    }))
}

pub(crate) fn vector_store_router(state: &Arc<ServerState>) -> Arc<dyn VectorStoreRouter> {
    let calls = router_calls(state)
        .map(|built| VectorCalls {
            call_types: built.call_types,
            batch: built.batch,
            // Both plans read the same catalog. Neither calls the generic messages dispatcher.
            routing: router_routing(SEARCH, Arc::clone(&state.shared.router), built.generic),
        })
        .map_err(Arc::new);
    Arc::new(RouterVectorStores {
        calls,
        router: Arc::clone(&state.shared.router),
        plans: true,
    })
}

#[async_trait]
impl VectorStoreRouter for RouterVectorStores {
    async fn search(
        &self,
        data: Object,
        input: &MessagesRouteInput,
    ) -> Option<Result<Json, GenericError>> {
        self.router.get()?;
        let (calls, args) = match self.prepare(SEARCH, data, input) {
            Ok(prepared) => prepared,
            Err(error) => return Some(Err(error)),
        };
        // The table installs the embedding executor even when the SDK handles a model-less search.
        let result = Box::pin(calls.call_types.call(SEARCH, args)).await;
        Some(result.and_then(json_answer))
    }

    async fn create(
        &self,
        data: Object,
        input: &MessagesRouteInput,
    ) -> Option<Result<Json, GenericError>> {
        self.router.get()?;
        let (calls, mut args) = match self.prepare(CREATE, data, input) {
            Ok(prepared) => prepared,
            Err(error) => return Some(Err(error)),
        };
        // Bind the group separately so it cannot overwrite the deployment model in the SDK kwargs.
        let model = match args.shift_remove(MODEL) {
            None | Some(Json::Null) => None,
            Some(Json::Text(name)) => Some(name),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Some(Err(GenericError::from(FailureCause::Argument {
                    key: String::from(MODEL),
                    expected: "a string",
                })));
            }
        };
        let result = Box::pin(calls.batch.avector_store_create(model.as_deref(), args)).await;
        Some(result.and_then(json_answer))
    }
}

impl RouterVectorStores {
    fn prepare(
        &self,
        route: &str,
        data: Object,
        input: &MessagesRouteInput,
    ) -> Result<(&VectorCalls, RequestMap), GenericError> {
        let calls = self
            .calls
            .as_ref()
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let routing = calls.routing.as_ref();
        let mut args: RequestMap = converted(data)?;
        if !self.plans {
            return Ok((calls, args));
        }
        match plan_messages_route(input, Some(routing)) {
            MessagesRoute::Blocked => {
                return Err(GenericError::from(blocked_model(input.model.as_deref())));
            }
            MessagesRoute::UserConfig => {
                let message = format!("user_config is not supported on {route}");
                let details = ResponseDetails::for_provider(message, input.model.clone(), "");
                return Err(GenericError::from(ErrorClass::BadRequest(Box::new(
                    details,
                ))));
            }
            MessagesRoute::Router {
                specific_deployment,
            } => {
                if let Some(model) = team_model(routing, input) {
                    args.insert(String::from(MODEL), Json::Text(model));
                }
                if specific_deployment {
                    args.insert(String::from("specific_deployment"), Json::Bool(true));
                }
            }
            // These endpoints accept an absent model and unknown groups still reach the router.
            MessagesRoute::MissingModel
            | MessagesRoute::NotFound
            | MessagesRoute::A2aAgent
            | MessagesRoute::Direct => {}
        }
        Ok((calls, args))
    }
}

fn json_answer(outcome: GenericOutcome) -> Result<Json, GenericError> {
    match outcome {
        GenericOutcome::Json(body) => Ok(body),
        GenericOutcome::Bytes(_) | GenericOutcome::Stream(_) | GenericOutcome::Http(_) => Err(
            GenericError::from(plain_error("the vector store call answered no JSON record")),
        ),
    }
}
