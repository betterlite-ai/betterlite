use super::{CallExecutors, ChatTarget, ports::CallPorts};
use super::{realtime_executors::realtime_executors, upload_handoff::UploadHandoff};
use crate::api::realtime_secret_routes::call::logging_state;
use crate::api::realtime_websocket_route::attempt::RealtimeAttempt;
use crate::api::responses_ws_auth::attempt::ResponsesAttempt;
use crate::app::inference::attempt_logging::AttemptLogging;
use crate::app::inference::completion_target::targets::DeploymentPick;
use crate::app::inference::router_routing::realtime::{request_calls, route};
use crate::app::inference::router_routing::selection::{SelectionError, websocket_failure};
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_ws_auth::{Failure, Status};
use betterlite_error::error::{ErrorClass, details::ApiDetails};
use betterlite_logging::http_analytics_loggers::delivery::PooledDelivery;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::catalog::{CatalogError, CatalogInputs, supabase};
use betterlite_logging::supabase::supabase_logging::callback::SupabaseCallback;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::{error::plain_error, state::LoggingHandle};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::Answer;
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RetryFailure, RouterError,
};
use betterlite_sdk::router_generic::ports::{AttemptFailure, GenericAttempt, GenericFallbacks};
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
pub(crate) struct WebsocketHandoffs {
    pub(crate) realtime: UploadHandoff<RealtimeAttempt>,
    pub(crate) responses: UploadHandoff<ResponsesAttempt>,
    pub(crate) supabase_slots: Arc<Semaphore>,
    pub(crate) supabase: Result<Arc<SupabaseCallback<PooledDelivery>>, CatalogError>,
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
#[derive(Clone)]
struct Sessions {
    entries: Arc<WebsocketHandoffs>,
    attempts: Arc<AttemptLogging>,
    picker: Arc<dyn DeploymentPick>,
}
struct Executor<T>(Sessions, fn(&WebsocketHandoffs) -> &UploadHandoff<T>);
pub(super) fn session_calls(
    state: &Arc<ServerState>,
    ports: &mut CallPorts,
    attempts: &Arc<AttemptLogging>,
    picker: &Arc<ChatTarget>,
    listed: &mut CallExecutors,
) -> Arc<WebsocketHandoffs> {
    ports.generic.fallbacks = Arc::new(SessionWalks {
        owned: Arc::clone(&ports.generic.fallbacks),
        engine: Arc::clone(&ports.generic.completion.parts.fallbacks),
    });
    let shared = &state.shared;
    let settings = &state.config.sections.callback_settings;
    let entries = Arc::new(WebsocketHandoffs {
        realtime: UploadHandoff::default(),
        responses: UploadHandoff::default(),
        supabase_slots: Arc::new(Semaphore::new(4)),
        supabase: supabase::build_callback(&CatalogInputs {
            config: Arc::new(state.config.clone()),
            http: shared.http.clone(),
            env: Arc::new(shared.environment.clone()),
            callback_settings: settings.callback_settings.clone(),
            tracker: shared.http.tracker.clone(),
            shutdown: CancellationToken::new(),
            aws: Arc::new(shared.aws_credentials.clone()),
        }),
    });
    listed.extend(realtime_executors(state, attempts));
    let sessions = Sessions {
        entries: Arc::clone(&entries),
        attempts: Arc::clone(attempts),
        picker: Arc::<ChatTarget>::clone(picker),
    };
    let realtime = Executor(sessions.clone(), RealtimeAttempt::handoff);
    let responses = Executor(sessions, ResponsesAttempt::handoff);
    listed.push((RealtimeAttempt::NAME.to_owned(), Arc::new(realtime)));
    listed.push((ResponsesAttempt::NAME.to_owned(), Arc::new(responses)));
    entries
}
#[async_trait]
impl<T: WebsocketAttempt> GenericCallExecutor for Executor<T> {
    async fn call(&self, request: GenericRequest) -> Answer {
        let key = text(&request.args, "websocket").unwrap_or_default();
        let session = (self.1)(&self.0.entries).get(key)?;
        let handle = request
            .logging
            .ok_or_else(|| plain_error("missing websocket logging state"))?;
        let attempts = &self.0.attempts;
        let started = attempts
            .stamp(&handle, &request.args, Some(T::NAME))
            .map_err(|error| error.class)?;
        let retries = match request.args.get("num_retries") {
            Some(Json::Number(number)) => number.as_u64().and_then(|num| u32::try_from(num).ok()),
            Some(Json::Text(raw)) => raw.trim().parse::<u32>().ok(),
            None | Some(Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_)) => None,
        };
        let picker = self.0.picker.as_ref();
        let outcome = session.run(request.args, picker, &handle).await;
        if let Err(mut class) = outcome {
            attempts.failed(&handle, &class, None, started).await;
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
    let guard = T::handoff(&entries).insert(&id, attempt);
    data.insert("websocket".to_owned(), JsonValue::String(guard.key.clone()));
    let outcome = route((calls, T::NAME), state, &data, key, &logging).await;
    drop(guard);
    outcome
        .map(|_| ())
        .map_err(|error| websocket_failure(SelectionError::Route(Box::new(error))))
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
// Keep the deployment retry count when a websocket attempt fails without an HTTP status; every other call keeps the owned walks.
struct SessionWalks {
    owned: Arc<dyn GenericFallbacks>,
    engine: Arc<dyn FallbackRuns>,
}
struct SessionCall(Arc<dyn GenericAttempt>);
#[async_trait]
impl GenericFallbacks for SessionWalks {
    fn update(&self, model: &str, args: &mut RequestMap, key: &str) -> Result<(), RouterError> {
        self.owned.update(model, args, key)
    }
    async fn run(&self, run: Box<FallbackRun>, attempt: Arc<dyn GenericAttempt>) -> Answer {
        let name = text(&run.request, "original_generic_function");
        if !matches!(name, Some(RealtimeAttempt::NAME | ResponsesAttempt::NAME)) {
            return self.owned.run(run, attempt).await;
        }
        let _acknowledgement = self
            .engine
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
    fn logging(&self) -> Option<&LoggingHandle> {
        self.0.logging()
    }
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let outcome = self.call_for_retry(request).await;
        outcome.map_err(RouterError::from)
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
