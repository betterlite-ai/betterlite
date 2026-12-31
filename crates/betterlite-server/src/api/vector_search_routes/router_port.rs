pub(in crate::api) mod dispatch;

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
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallType;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;

use super::TIMED_OUT;
use super::leg::leg_arguments;
use super::processing::{invoke, provider_headers};
use super::registry::{RegistryError, Stores};
use super::sdk::{InvokeError, Pending};
use crate::api::vector_store_routes::executor::update_executor;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::messages_call::plan::MessagesRouteInput;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;
use crate::state::shared::routed_stores;
use tokio::sync::OnceCell;

pub(crate) const SEARCH: RouterCallType = RouterCallType::AvectorStoreSearch;
pub(crate) const CREATE: RouterCallType = RouterCallType::AvectorStoreCreate;
pub(crate) const UPDATE: RouterCallType = RouterCallType::AvectorStoreUpdate;

type NamedExecutor = (String, Arc<dyn GenericCallExecutor>);

// An empty proxy router slot leaves the SDK call to the route.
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
    async fn update(
        &self,
        data: &Object,
        input: &MessagesRouteInput,
        caller: &UserAPIKeyAuth,
    ) -> Option<Result<Json, GenericError>>;
}

struct VectorStoreExecutor {
    server: Arc<ServerState>,
    // a store setup failure answers each call, so the router's other call types still build
    stores: Arc<Result<Stores, RegistryError>>,
    route: RouteType,
    metadata: Arc<AttemptMetadata>,
    clock: Arc<dyn WrapperClock>,
}

pub(crate) fn vector_store_executors(
    state: &Arc<ServerState>,
) -> Result<[NamedExecutor; 3], RouterCallsError> {
    let metadata = Arc::new(router_metadata(state)?);
    let stores = Arc::new(Stores::new(state, routed_stores(state)));
    let clock: Arc<dyn WrapperClock> = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    let calls = [
        (SEARCH, RouteType::VectorStoreSearch),
        (CREATE, RouteType::VectorStoreCreate),
        (UPDATE, RouteType::VectorStoreUpdate),
    ];
    Ok(calls.map(|(name, route)| {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(VectorStoreExecutor {
            server: Arc::clone(state),
            stores: Arc::clone(&stores),
            route,
            metadata: Arc::clone(&metadata),
            clock: Arc::clone(&clock),
        });
        (String::from(name.as_str()), executor)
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
        let logging = self
            .logging(&request)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let mut body = Box::pin(self.execute(stores, kwargs, logging)).await?;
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
    async fn execute(
        &self,
        stores: &Stores,
        kwargs: &RequestMap,
        mut logging: LoggingState,
    ) -> Result<Json, GenericError> {
        let server = self.server.as_ref();
        let redactor = &server.executor.redactor;
        if self.route == RouteType::VectorStoreUpdate {
            let failure = OnceCell::new();
            let source = Pending {
                server,
                pool: &stores.clients,
                failure: &failure,
                studio_create: None,
                verify: None,
            };
            let call = update_executor(server, stores, kwargs, source, logging);
            let result = Box::pin(call).await;
            if let Some(error) = failure.into_inner() {
                let provider = text(kwargs, "custom_llm_provider").unwrap_or("openai");
                return Err(reraised(&error, redactor, provider));
            }
            return result;
        }
        let arguments = serde_json::to_value(kwargs)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let (args, provider) = leg_arguments(arguments).map_err(GenericError::from)?;
        let call = invoke(server, stores, self.route, args, &mut logging);
        Box::pin(call)
            .await
            .map_err(|error| reraised(&error, redactor, &provider))
    }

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
    router_error(route_class(error, redactor, provider), headers)
}

pub(in crate::api) fn router_error(class: ErrorClass, headers: Option<&HeaderMap>) -> GenericError {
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
