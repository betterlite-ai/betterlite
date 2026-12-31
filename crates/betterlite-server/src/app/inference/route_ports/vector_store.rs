use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_call_types::ports::{Answer, Engine, Executor};

use super::blocked_model;
use crate::api::vector_search_routes::router_port::{CREATE, SEARCH, UPDATE, VectorStoreRouter};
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
}

struct VectorCalls {
    call_types: Arc<RouterCallTypes>,
    batch: Arc<RouterBatchCalls>,
    // A user router runs without the proxy's team mapping and deployment plan.
    routing: Option<Arc<dyn MessagesRouting>>,
}

impl VectorCalls {
    // The proxy table is shared. Only the update executor and this caller's engine
    // are needed for a request-local view of the same deployments and counters.
    fn update_table(&self, caller: &UserAPIKeyAuth) -> Result<Arc<RouterCallTypes>, GenericError> {
        let table = &self.call_types;
        if self.routing.is_none() {
            // user_vector_stores already bound this request's caller.
            return Ok(Arc::clone(table));
        }
        let name = UPDATE.as_str();
        let executor = table.executors.executor(name)?;
        let executors = GenericExecutors::new(vec![(name.to_owned(), executor)])
            .map_err(|error| plain_error(&error.to_string()))?;
        Ok(Arc::new(RouterCallTypes {
            generic: Arc::new(CallerEngine {
                inner: Arc::clone(&table.generic),
                caller: Arc::new(caller.clone()),
            }),
            executors,
            moderation: Arc::clone(&table.moderation),
            responses: Arc::clone(&table.responses),
            search: Arc::clone(&table.search),
            container: Arc::clone(&table.container),
            assistants: Arc::clone(&table.assistants),
            embeddings: Arc::clone(&table.embeddings),
        }))
    }
}

// _route_user_config_request's Router(**config): the call runs on the user router's own calls and catalog
pub(crate) async fn user_vector_stores(
    state: &Arc<ServerState>,
    document: JsonValue,
    caller: &UserAPIKeyAuth,
) -> Result<Arc<dyn VectorStoreRouter>, UserConfigRefusal> {
    let read = serde_json::from_value::<Json>(document);
    let user_config = read.map_err(|error| UserConfigRefusal::Invalid {
        message: error.to_string(),
        param: Some("user_config".to_owned()),
    })?;
    let users = UserRouterSource {
        state: Arc::clone(state),
    };
    let mut user = users.build_checked(user_config).await?;
    // Bind only the fresh per-request table so the SDK still owns embedding setup and model selection.
    let table = Arc::get_mut(&mut user.calls)
        .and_then(|calls| Arc::get_mut(&mut calls.call_types))
        .ok_or_else(|| UserConfigRefusal::Build("user router calls are shared".to_owned()))?;
    table.generic = Arc::new(CallerEngine {
        inner: Arc::clone(&table.generic),
        caller: Arc::new(caller.clone()),
    });
    let calls = VectorCalls {
        call_types: Arc::clone(&user.calls.call_types),
        batch: Arc::clone(&user.calls.batch),
        routing: None,
    };
    Ok(Arc::new(RouterVectorStores {
        calls: Ok(calls),
        router: user.router,
    }))
}

struct CallerEngine {
    inner: Arc<dyn Engine>,
    caller: Arc<UserAPIKeyAuth>,
}

#[async_trait]
impl Engine for CallerEngine {
    async fn routed(
        &self,
        mut request: GenericRequest,
        executor: Executor,
        blocking: bool,
    ) -> Answer {
        request.caller = Some(Arc::clone(&self.caller));
        self.inner.routed(request, executor, blocking).await
    }

    async fn dispatch(&self, mut request: GenericRequest) -> Answer {
        request.caller = Some(Arc::clone(&self.caller));
        self.inner.dispatch(request).await
    }

    async fn passthrough(&self, mut request: GenericRequest) -> Answer {
        request.caller = Some(Arc::clone(&self.caller));
        self.inner.passthrough(request).await
    }
}

pub(crate) fn vector_store_router(state: &Arc<ServerState>) -> Arc<dyn VectorStoreRouter> {
    let calls = router_calls(state)
        .map(|built| VectorCalls {
            call_types: built.call_types,
            batch: built.batch,
            // Both plans read the same catalog. Neither calls the generic messages dispatcher.
            routing: Some(router_routing(
                SEARCH.as_str(),
                Arc::clone(&state.shared.router),
                built.generic,
            )),
        })
        .map_err(Arc::new);
    Arc::new(RouterVectorStores {
        calls,
        router: Arc::clone(&state.shared.router),
    })
}

enum VectorCall<'key> {
    Search,
    Create,
    Update(&'key UserAPIKeyAuth),
}

#[async_trait]
impl VectorStoreRouter for RouterVectorStores {
    async fn search(
        &self,
        data: Object,
        input: &MessagesRouteInput,
    ) -> Option<Result<Json, GenericError>> {
        self.call(VectorCall::Search, &data, input).await
    }

    async fn update(
        &self,
        data: &Object,
        input: &MessagesRouteInput,
        caller: &UserAPIKeyAuth,
    ) -> Option<Result<Json, GenericError>> {
        self.call(VectorCall::Update(caller), data, input).await
    }

    async fn create(
        &self,
        data: Object,
        input: &MessagesRouteInput,
    ) -> Option<Result<Json, GenericError>> {
        self.call(VectorCall::Create, &data, input).await
    }
}

impl RouterVectorStores {
    async fn call(
        &self,
        operation: VectorCall<'_>,
        data: &Object,
        input: &MessagesRouteInput,
    ) -> Option<Result<Json, GenericError>> {
        self.router.get()?;
        let answer = self.execute(operation, data, input).await;
        Some(answer.and_then(json_answer))
    }

    async fn execute(
        &self,
        operation: VectorCall<'_>,
        data: &Object,
        input: &MessagesRouteInput,
    ) -> Answer {
        let calls = self
            .calls
            .as_ref()
            .map_err(|error| plain_error(&error.to_string()))?;
        let mut args: RequestMap = converted(data)?;
        let (route, call_types) = match operation {
            VectorCall::Search => (SEARCH, Some(Arc::clone(&calls.call_types))),
            VectorCall::Update(key) => (UPDATE, Some(calls.update_table(key)?)),
            VectorCall::Create => (CREATE, None),
        };
        if let Some(routing) = calls.routing.as_deref() {
            Self::apply_plan(route.as_str(), routing, input, &mut args)?;
        }
        if let Some(table) = call_types {
            // The table installs the embedding executor only for search.
            return Box::pin(table.call(route.as_str(), args)).await;
        }
        // Create binds the group separately so it cannot overwrite the deployment model.
        let model = match args.shift_remove(MODEL) {
            None | Some(Json::Null) => None,
            Some(Json::Text(name)) => Some(name),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(GenericError::from(FailureCause::Argument {
                    key: String::from(MODEL),
                    expected: "a string",
                }));
            }
        };
        Box::pin(calls.batch.avector_store_create(model.as_deref(), args)).await
    }

    fn apply_plan(
        route: &str,
        routing: &dyn MessagesRouting,
        input: &MessagesRouteInput,
        args: &mut RequestMap,
    ) -> Result<(), GenericError> {
        match plan_messages_route(input, Some(routing)) {
            MessagesRoute::Blocked => {
                return Err(GenericError::from(blocked_model(input.model.as_deref())));
            }
            MessagesRoute::UserConfig => {
                let message = format!("user_config is not supported on {route}");
                let details = ResponseDetails::for_provider(message, input.model.clone(), "");
                let class = ErrorClass::BadRequest(Box::new(details));
                return Err(GenericError::from(class));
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
        Ok(())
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
