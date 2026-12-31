mod store;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::vector_store_http_write::error::HeaderMap;
use betterlite_core::api::vector_store_search::error::raised_exception;
use betterlite_error::error::details::{ResponseDetails, TimeoutDetails, TimeoutStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;

use super::TIMED_OUT;
use super::processing::provider_headers;
use super::registry::{RegistryError, Stores};
use super::sdk::InvokeError;
use crate::api::vector_store_routes::executor::{Action, read_executors};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::CallExecutors;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::messages_call::plan::MessagesRouteInput;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

pub(crate) const SEARCH: &str = "avector_store_search";
pub(crate) const CREATE: &str = "avector_store_create";

pub(in crate::api) type NamedExecutor = (String, Arc<dyn GenericCallExecutor>);

pub(crate) struct StoreContext {
    pub(crate) caller: Arc<UserAPIKeyAuth>,
    pub(crate) logging: LoggingHandle,
}

// An empty router slot leaves the SDK call to the route.
#[async_trait]
pub(crate) trait VectorStoreRouter: Send + Sync {
    async fn search(
        &self,
        data: Object,
        input: &MessagesRouteInput,
    ) -> Option<Result<Json, GenericError>>;
    async fn create(
        &self,
        data: Object,
        input: &MessagesRouteInput,
    ) -> Option<Result<Json, GenericError>>;
    async fn retrieve(
        &self,
        data: Object,
        input: &MessagesRouteInput,
        context: StoreContext,
    ) -> Option<Result<Json, GenericError>>;
    async fn list(
        &self,
        data: Object,
        input: &MessagesRouteInput,
        context: StoreContext,
    ) -> Option<Result<Json, GenericError>>;
    async fn delete(
        &self,
        data: Object,
        input: &MessagesRouteInput,
        context: StoreContext,
    ) -> Option<Result<Json, GenericError>>;
}

pub(in crate::api) enum Endpoint {
    SearchCreate(RouteType),
    Store(Action),
}

struct VectorStoreExecutor {
    server: Arc<ServerState>,
    // a store setup failure answers each call, so the router's other call types still build
    stores: Arc<Result<Stores, RegistryError>>,
    route: Endpoint,
    metadata: Arc<AttemptMetadata>,
    clock: Arc<dyn WrapperClock>,
}

// the search executor first, then the create one
pub(crate) fn vector_store_executors(
    state: &Arc<ServerState>,
) -> Result<CallExecutors, RouterCallsError> {
    let metadata = Arc::new(router_metadata(state)?);
    let stores = Arc::new(Stores::new(state, routed_stores(state)));
    let clock: Arc<dyn WrapperClock> = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    let named = |name: &str, route| {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(VectorStoreExecutor {
            server: Arc::clone(state),
            stores: Arc::clone(&stores),
            route,
            metadata: Arc::clone(&metadata),
            clock: Arc::clone(&clock),
        });
        (String::from(name), executor)
    };
    let mut calls = vec![
        named(SEARCH, Endpoint::SearchCreate(RouteType::VectorStoreSearch)),
        named(CREATE, Endpoint::SearchCreate(RouteType::VectorStoreCreate)),
    ];
    calls.extend(read_executors(named));
    Ok(calls)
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
        let logging = self
            .logging(&request)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let arguments = serde_json::to_value(kwargs)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let mut body = Box::pin(self.run(stores, arguments, logging)).await?;
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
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

// the SDK's exception as the router re-raises it to the route, so a provider answer keeps its headers
fn reraised(error: &InvokeError, redactor: &Redactor, provider: &str) -> GenericError {
    let headers = match error {
        InvokeError::Sdk(sdk) => provider_headers(sdk),
        InvokeError::Policy(_)
        | InvokeError::Transport(_)
        | InvokeError::Deadline(_)
        | InvokeError::Closed(_)
        | InvokeError::Worker(_) => None,
    };
    generic_failure(route_class(error, redactor, provider), headers)
}

pub(in crate::api) fn generic_failure(
    class: ErrorClass,
    headers: Option<&HeaderMap>,
) -> GenericError {
    // header_map writes every provider header as text
    let response_headers = headers.map(|held| {
        let texts = held.iter().filter_map(|(name, value)| match value {
            Json::Text(text) => Some((name.clone(), text.clone())),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        });
        Box::new(texts.collect::<ResponseHeaders>())
    });
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(class),
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers,
    }))
}

// the class the route answers from: the SDK's own text on exception_type's class, and the transport deadline as the Timeout the direct call answers 408
fn route_class(error: &InvokeError, redactor: &Redactor, provider: &str) -> ErrorClass {
    match error {
        InvokeError::Sdk(sdk) => raised_exception(sdk, redactor).unwrap_or_else(|| {
            // the bare TypeError, which the route answers 400 with no type, param or code of its own
            let message = redactor.redact_string(&sdk.to_string());
            ErrorClass::BadRequest(Box::new(ResponseDetails::for_provider(
                message, None, provider,
            )))
        }),
        InvokeError::Deadline(_) => {
            let context = ErrorContext {
                message: String::from(TIMED_OUT),
                model: None,
                provider: Some(provider.to_owned()),
                max_retries: None,
                num_retries: None,
                body_type: None,
                body_param: None,
                body_code: None,
            };
            ErrorClass::Timeout(Box::new(TimeoutDetails {
                context,
                original_status: TimeoutStatus::default(),
            }))
        }
        InvokeError::Policy(_)
        | InvokeError::Transport(_)
        | InvokeError::Closed(_)
        | InvokeError::Worker(_) => plain_error(&error.to_string()),
    }
}
