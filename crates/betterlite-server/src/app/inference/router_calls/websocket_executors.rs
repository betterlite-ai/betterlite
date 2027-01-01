use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_ws_auth::{Failure, Status};
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use std::sync::{Arc, Mutex};

use super::CallExecutors;
use super::realtime_executors::realtime_executors;
use super::upload_handoff::UploadHandoff;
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

pub(super) fn websocket_executors(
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
        if let Err(class) = session
            .run(request.args, self.picker.as_ref(), &handle)
            .await
        {
            self.attempts.failed(&handle, &class, None, started).await;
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
