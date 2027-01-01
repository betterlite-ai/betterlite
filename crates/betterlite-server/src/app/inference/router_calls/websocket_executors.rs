use crate::api::responses_routes::attempt::policy::Walks;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_ws_auth::{Failure, Status};
use betterlite_error::error::{ErrorClass, details::ApiDetails};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksAdapter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::{error::plain_error, state::LoggingHandle};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RetryFailure, RouterError,
};
use betterlite_sdk::router_generic::ports::{AttemptFailure, GenericAttempt, GenericFallbacks};
use std::sync::{Arc, Mutex};

use super::{CallExecutors, realtime_executors::realtime_executors, upload_handoff::UploadHandoff};
use crate::api::realtime_secret_routes::call::logging_state;
use crate::api::realtime_websocket_route::attempt::RealtimeAttempt;
use crate::api::responses_ws_auth::attempt::ResponsesAttempt;
use crate::app::inference::attempt_logging::AttemptLogging;
use crate::app::inference::completion_target::targets::DeploymentPick;
use crate::app::inference::router_routing::realtime::{Route, request_calls};
use crate::messages_call::MessagesCallError;
use crate::state::ServerState;

#[derive(Default)]
pub(crate) struct WebsocketHandoffs {
    pub(crate) realtime: UploadHandoff<RealtimeAttempt>,
    pub(crate) responses: UploadHandoff<ResponsesAttempt>,
}

#[async_trait]
pub(crate) trait WebsocketAttempt: Send + Sync + Sized + 'static {
    const NAME: &'static str;
    fn handoff(entries: &WebsocketHandoffs) -> &UploadHandoff<Self>;
    async fn run(
        &self,
        args: RequestMap,
        picker: &dyn DeploymentPick,
        handle: &LoggingHandle,
    ) -> Result<(), ErrorClass>;
}

struct Executor<T> {
    entries: Arc<WebsocketHandoffs>,
    attempts: Arc<AttemptLogging>,
    picker: Arc<dyn DeploymentPick>,
    handoff: fn(&WebsocketHandoffs) -> &UploadHandoff<T>,
}

pub(super) fn session_calls(
    state: &Arc<ServerState>,
    attempts: &Arc<AttemptLogging>,
    picker: Arc<dyn DeploymentPick>,
) -> (CallExecutors, Arc<WebsocketHandoffs>) {
    let entries = Arc::new(WebsocketHandoffs::default());
    let mut listed = realtime_executors(state, attempts);
    listed.push((
        RealtimeAttempt::NAME.to_owned(),
        Arc::new(Executor {
            entries: Arc::clone(&entries),
            attempts: Arc::clone(attempts),
            picker: Arc::clone(&picker),
            handoff: RealtimeAttempt::handoff,
        }),
    ));
    listed.push((
        ResponsesAttempt::NAME.to_owned(),
        Arc::new(Executor {
            entries: Arc::clone(&entries),
            attempts: Arc::clone(attempts),
            picker,
            handoff: ResponsesAttempt::handoff,
        }),
    ));
    (listed, entries)
}

#[async_trait]
impl<T: WebsocketAttempt> GenericCallExecutor for Executor<T> {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let key = text(&request.args, "websocket").unwrap_or_default();
        let session = (self.handoff)(&self.entries).get(key)?;
        let handle = request
            .logging
            .ok_or_else(|| plain_error("missing websocket logging state"))?;
        let started = self
            .attempts
            .stamp(&handle, &request.args, Some(T::NAME))
            .map_err(|error| error.class)?;
        let retries = match request.args.get("num_retries") {
            Some(Json::Number(n)) => n.as_u64().and_then(|count| u32::try_from(count).ok()),
            Some(Json::Text(raw)) => raw.trim().parse::<u32>().ok(),
            None | Some(Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_)) => None,
        };
        let outcome = session
            .run(request.args, self.picker.as_ref(), &handle)
            .await;
        if let Err(mut class) = outcome {
            self.attempts.failed(&handle, &class, None, started).await;
            if let ErrorClass::Unclassified(context) = &mut class {
                context.num_retries = retries;
            } else if let ErrorClass::Api(details) = &mut class {
                details.context.num_retries = retries;
            } else if let ErrorClass::BadRequest(details) = &mut class {
                details.num_retries = retries;
            }
            return Err(GenericError::from(class));
        }
        Ok(GenericOutcome::Json(Json::Object(RequestMap::new())))
    }
}

pub(crate) async fn websocket<T: WebsocketAttempt>(
    state: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    mut data: Object,
    logging: Arc<Mutex<LoggingState>>,
    attempt: T,
) -> Result<(), Failure> {
    let internal = |message| Failure {
        status: Status::Integer(500),
        message,
    };
    let calls = request_calls(state)
        .await
        .map_err(|error| internal(error.to_string()))?;
    let id = logging
        .lock()
        .map_err(|error| internal(error.to_string()))?
        .litellm_call_id
        .clone();
    let entries = Arc::clone(&calls.websockets);
    let route = Route {
        calls,
        route_type: T::NAME,
    };
    let guard = T::handoff(&entries).insert(&id, attempt);
    data.insert("websocket".to_owned(), JsonValue::String(guard.key.clone()));
    let outcome = route.call(state, &data, key, &logging).await;
    drop(guard);
    outcome.map(|_| ()).map_err(|error| Failure {
        status: Status::Integer(i64::from(error.status())),
        message: if let MessagesCallError::NotFound(missing) = &error {
            format!("400: {{'error': '{missing}'}}")
        } else {
            error.to_string()
        },
    })
}

pub(crate) fn provider_error(message: &str, status: Option<u16>) -> ErrorClass {
    match (status, plain_error(message)) {
        (Some(status), ErrorClass::Unclassified(context)) => {
            ErrorClass::Api(Box::new(ApiDetails {
                status,
                context: *context,
            }))
        }
        (_, class) => class,
    }
}

pub(crate) fn take_state(
    server: &ServerState,
    model: &str,
    name: &str,
    handle: &LoggingHandle,
) -> Result<LoggingState, ErrorClass> {
    let placeholder = logging_state(server, model, name, &RequestMap::new())
        .map_err(|error| plain_error(&error.message))?;
    handle.replace_state(placeholder)
}

// Keep the deployment retry count when a websocket attempt fails without an HTTP status.
pub(super) struct SessionWalks(pub(super) Arc<GenericFallbacksAdapter>);

struct SessionCall(Arc<dyn GenericAttempt>);

#[async_trait]
impl GenericFallbacks for SessionWalks {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        self.0.update(model, request, metadata_key)
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        if !matches!(
            text(&run.request, "original_generic_function"),
            Some(RealtimeAttempt::NAME | ResponsesAttempt::NAME)
        ) {
            return Walks(Arc::clone(&self.0)).run(run, attempt).await;
        }
        let engine = FallbacksAdapter {
            source: Arc::clone(&self.0.source),
            config: Arc::clone(&self.0.config),
        };
        let _acknowledgement = engine
            .run(run, Arc::new(SessionCall(attempt)))
            .await
            .map_err(|error| GenericError::from(error.class))?;
        Ok(GenericOutcome::Json(Json::Object(RequestMap::new())))
    }
}

fn retry_failure(failure: AttemptFailure) -> RetryFailure {
    let class = failure.error.class();
    let count = class.metadata().retry.num_retries;
    let mut error = RouterError::from(class);
    error.num_retries = count.map(i64::from);
    let mut retry = RetryFailure::from(error);
    retry.pre_routing = failure.stamps;
    if let GenericError::Failed(details) = failure.error {
        retry.error.failed_deployment_id = details.failed_deployment_id;
        retry.retry_skip_deployment_id = details.retry_skip_deployment_id;
        retry.error.response_headers = details.response_headers;
    }
    retry
}

#[async_trait]
impl AsyncAttempt for SessionCall {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        self.call_for_retry(request)
            .await
            .map_err(RouterError::from)
    }

    async fn call_for_retry(&self, mut request: RequestMap) -> Result<AsyncAnswer, RetryFailure> {
        const CONTROLS: &str = "original_function fallbacks context_window_fallbacks \
            content_policy_fallbacks model_group_retry_policy num_retries";
        for key in CONTROLS.split_ascii_whitespace() {
            request.shift_remove(key);
        }
        let result = self.0.call_for_retry(request).await;
        let GenericOutcome::Json(body) = result.map_err(retry_failure)?.outcome else {
            let error = RouterError::from("unexpected websocket answer");
            return Err(RetryFailure::from(error));
        };
        Ok(AsyncAnswer::Response(Box::new(body)))
    }
}
