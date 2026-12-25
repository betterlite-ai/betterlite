use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;

use super::leg::sdk_leg;
use super::registry::{RegistryError, Stores};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

pub(crate) const SEARCH: &str = "avector_store_search";
const CREATE: &str = "avector_store_create";

type NamedExecutor = (String, Arc<dyn GenericCallExecutor>);

// Router.avector_store_search and Router.avector_store_create; None while the proxy's router slot is empty, so the route calls the SDK itself
#[async_trait]
pub(crate) trait VectorStoreRouter: Send + Sync {
    async fn search(&self, data: Object) -> Option<Result<Json, GenericError>>;
    async fn create(&self, data: Object) -> Option<Result<Json, GenericError>>;
}

// factory_function's litellm.vector_stores.asearch and acreate: the merged arguments run the SDK call the route makes without a router
struct VectorStoreExecutor {
    server: Arc<ServerState>,
    // a store setup failure answers each call, so the router's other call types still build
    stores: Arc<Result<Stores, RegistryError>>,
    route: RouteType,
    metadata: Arc<AttemptMetadata>,
    clock: Arc<dyn WrapperClock>,
}

// the search executor first, then the create one
pub(crate) fn vector_store_executors(
    state: &Arc<ServerState>,
) -> Result<[NamedExecutor; 2], RouterCallsError> {
    let metadata = Arc::new(router_metadata(state)?);
    let stores = Arc::new(Stores::new(state, routed_stores(state)));
    let clock: Arc<dyn WrapperClock> = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    let calls = [
        (SEARCH, RouteType::VectorStoreSearch),
        (CREATE, RouteType::VectorStoreCreate),
    ];
    Ok(calls.map(|(name, route)| {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(VectorStoreExecutor {
            server: Arc::clone(state),
            stores: Arc::clone(&stores),
            route,
            metadata: Arc::clone(&metadata),
            clock: Arc::clone(&clock),
        });
        (String::from(name), executor)
    }))
}

#[async_trait]
impl GenericCallExecutor for VectorStoreExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.clock.now();
        let stores = self
            .stores
            .as_ref()
            .as_ref()
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let kwargs = &request.args;
        let mut logging = self
            .logging(&request)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let arguments = serde_json::to_value(kwargs)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let server = self.server.as_ref();
        let leg = sdk_leg(server, stores, self.route, arguments, &mut logging);
        let mut body = Box::pin(leg).await.map_err(GenericError::from)?;
        // GenericRequest carries no route record until B10434, so the step reads the merged arguments
        let update = MetadataUpdate {
            logging: None,
            call_type: &request.call_type,
            model: text(kwargs, "model"),
            request: kwargs,
            times: CallTimes {
                start,
                end: self.clock.now(),
            },
            answer: None,
        };
        update_answer(self.metadata.as_ref(), &mut body, update).await;
        Ok(GenericOutcome::Json(body))
    }
}

impl VectorStoreExecutor {
    // function_setup's logging object for kwargs that carry none, under the call id the route gave the request
    fn logging(&self, request: &GenericRequest) -> Result<LoggingState, LoggingStateError> {
        let call_id = text(&request.args, "litellm_call_id").map_or_else(
            || (self.server.executor.next_id)().to_string(),
            str::to_owned,
        );
        let model = text(&request.args, "model").unwrap_or_default();
        let redactor = &self.server.executor.redactor;
        logging_state(redactor, &request.call_type, model, &call_id, &request.args)
    }
}

fn text<'args>(args: &'args RequestMap, key: &str) -> Option<&'args str> {
    match args.get(key) {
        Some(Json::Text(value)) => Some(value.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}
