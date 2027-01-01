use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest};
use bytes::Bytes;
use futures_util::FutureExt as _;
use tokio::task::JoinError;

use super::failure::{class_failure, generic_failure};
use super::{AgentRoute, calls_routing, routed};
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, handle_llm_api_exception,
};
use crate::api::realtime_routes::{RealtimeFailure, UpstreamAnswer};
use crate::api::realtime_secret_routes::call::logging_state;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::realtime_executors::Reply;
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::route_read_through::route_with_read_through;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub(crate) enum RequestCallsError {
    #[error(transparent)]
    Build(#[from] RouterCallsError),
    #[error("router initialization failed: {0}")]
    Worker(#[from] JoinError),
}

// Standalone routes may lack the startup bundle, whose TLS clients read certificate files.
pub(crate) async fn request_calls(
    state: &Arc<ServerState>,
) -> Result<RouterCalls, RequestCallsError> {
    if let Some(calls) = state.shared.router_calls.get() {
        return Ok(calls.clone());
    }
    let server = Arc::clone(state);
    let worker = state
        .shared
        .http
        .tracker
        .spawn_blocking(move || router_calls(&server));
    worker.await?.map_err(RequestCallsError::Build)
}

struct Direct {
    route_type: &'static str,
    executor: Arc<dyn GenericCallExecutor>,
}

#[async_trait]
impl MessagesDispatch for Direct {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let request = GenericRequest {
            call_type: self.route_type.to_owned(),
            args: converted(data).map_err(|class| class_failure(&class))?,
            logging: logging.map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: None,
        };
        let outcome = self.executor.call(request).await.map_err(generic_failure)?;
        routed(outcome)
    }
}

fn steps(
    calls: &RouterCalls,
    route_type: &'static str,
    state: &ServerState,
    key: &UserAPIKeyAuth,
) -> Result<MessagesCallSteps, MessagesCallError> {
    let executor = calls
        .call_types
        .executors
        .executor(route_type)
        .map_err(generic_failure)?;
    let dispatch: Arc<dyn MessagesDispatch> = Arc::new(Direct {
        route_type,
        executor,
    });
    let routing = if matches!(route_type, "_arealtime" | "_aresponses_websocket") {
        AgentRoute {
            services: state.jwt_team_authorization.agents.clone(),
            key: Some(key.clone()),
            bridge: Arc::clone(&dispatch),
        }
        .routing(&state.shared, route_type, Arc::clone(&calls.generic), None)
    } else {
        state
            .shared
            .router_views
            .current()
            .map(|_| calls_routing(route_type, Arc::clone(&state.shared.router), calls))
    };
    let parts = MessagesCallParts {
        dispatch,
        routing,
        read_through: None,
        mock: state.config.sections.mock_testing_params,
        user_model: state.shared.cli.user_model.clone(),
    };
    Ok(MessagesCallSteps::new(route_type, parts))
}

pub(crate) struct Route {
    pub(crate) calls: RouterCalls,
    pub(crate) route_type: &'static str,
}

impl Route {
    pub(crate) async fn call(
        self,
        state: &Arc<ServerState>,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        logging: &Arc<Mutex<LoggingState>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let model = data.get("model").and_then(JsonValue::as_str);
        let reader = state.model_read_through.read_through.as_deref();
        let server = Arc::clone(state);
        let request = data.clone();
        let auth = key.clone();
        let shared_log = Arc::clone(logging);
        let admin = auth_is_proxy_admin(key);
        // Read-through can install the first router, so rebuild the steps on the retry.
        let retry = move || {
            let body = request.clone();
            let attempt_log = Arc::clone(&shared_log);
            let steps = steps(&self.calls, self.route_type, &server, &auth);
            async move { steps?.call(body, admin, Some(&attempt_log)).await }
        };
        route_with_read_through(model, reader, retry).boxed().await
    }
}

pub(crate) async fn send(
    state: &Arc<ServerState>,
    route_type: &'static str,
    fields: &RequestMap,
    key: Option<&UserAPIKeyAuth>,
) -> Result<UpstreamAnswer, Box<ProxyException>> {
    let data: JsonMap = converted(fields).map_err(|class| {
        Box::new(RealtimeFailure::internal(class_failure(&class).to_string()).proxy_exception())
    })?;
    let minimal;
    let auth = if let Some(record) = key {
        record
    } else {
        minimal = token_auth(&data)?;
        &minimal
    };
    let model = data.get("model").and_then(JsonValue::as_str);
    let name = model.unwrap_or_default();
    let initial = logging_state(state, name, route_type, &RequestMap::new())
        .map_err(|error| Box::new(error.proxy_exception()))?;
    let logging = Arc::new(Mutex::new(initial));
    let error = match attempt(state, route_type, &data, auth, &logging).await {
        Ok(answer) => return Ok(answer),
        Err(error) => error,
    };
    let caught = RouteCallError { route_type, error };
    Err(failed(state, auth, data, caught, &logging).await)
}

async fn failed(
    state: &ServerState,
    auth: &UserAPIKeyAuth,
    mut data: JsonMap,
    caught: RouteCallError,
    logging: &Arc<Mutex<LoggingState>>,
) -> Box<ProxyException> {
    data.remove("openai_ephemeral_key");
    data.remove("sdp_body");
    let failure = LlmApiFailure::from(caught);
    let call = FailureCall {
        key: auth,
        data,
        call_id: None,
        model_id: None,
        version: None,
        redactor: &state.redactor,
        notices: &state.proxy_diagnostics.notices,
        timing: state.config.sections.detailed_timing,
        logging: state
            .shared
            .router_calls
            .get()
            .map(|calls| calls.realtime_failure.logging(logging)),
    };
    let handler = handle_llm_api_exception(failure, call, &state.shared.proxy_logging);
    match Box::pin(handler).await {
        LlmApiAnswer::Proxy(mut proxy) => {
            // Realtime wraps both routing and provider errors without the shared accounting headers.
            proxy.headers.clear();
            proxy
        }
        LlmApiAnswer::Status(status) => Box::new(
            RealtimeFailure::http(status.status, status.detail.to_string()).proxy_exception(),
        ),
    }
}

async fn attempt(
    state: &Arc<ServerState>,
    route_type: &'static str,
    data: &JsonMap,
    auth: &UserAPIKeyAuth,
    logging: &Arc<Mutex<LoggingState>>,
) -> Result<UpstreamAnswer, MessagesCallError> {
    let calls = request_calls(state)
        .await
        .map_err(|error| class_failure(&plain_error(&error.to_string())))?;
    let outcome = Route { calls, route_type }
        .call(state, data, auth, logging)
        .await?;
    let MessagesOutcome::Message { body, .. } = outcome else {
        return Err(class_failure(&plain_error(
            "a realtime HTTP request returned a stream",
        )));
    };
    let reply: Reply = converted(body).map_err(|class| class_failure(&class))?;
    let bytes = STANDARD
        .decode(reply.body)
        .map_err(|error| class_failure(&plain_error(&error.to_string())))?;
    Ok(UpstreamAnswer {
        status: reply.status,
        content_type: reply.content_type,
        body: Bytes::from(bytes),
    })
}

fn token_auth(data: &JsonMap) -> Result<UserAPIKeyAuth, Box<ProxyException>> {
    let mut fields = BTreeMap::new();
    if let Some(JsonValue::Object(metadata)) = data.get("metadata") {
        for name in ["user_id", "team_id"] {
            if let Some(JsonValue::String(value)) = metadata.get(&format!("user_api_key_{name}")) {
                fields.insert(name.to_owned(), JsonData::String(value.clone()));
            }
        }
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields))
        .map_err(|error| Box::new(RealtimeFailure::internal(error.to_string()).proxy_exception()))
}
