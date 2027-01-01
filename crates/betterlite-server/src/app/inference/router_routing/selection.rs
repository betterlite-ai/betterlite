use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_ws_auth::{Failure, Status};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};
use thiserror::Error;

use super::agents::AgentRoute;
use super::calls_routing;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_calls::realtime_executors::credential_order::load_credentials;
use crate::app::inference::router_completion::chat_target::startup_marker;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::plan::{MessagesRoute, plan_messages_route, route_input};
use crate::messages_call::steps::shared_steps;
use crate::messages_call::{MessagesCallError, merge_overrides};
use crate::route_read_through::route_with_read_through;
use crate::state::ServerState;

const ACOMPLETION: &str = "acompletion";
// the function name _update_kwargs_with_deployment picks its metadata key, tool merge and timeout by
const GENERIC_FUNCTION: &str = "_ageneric_api_call_with_fallbacks";

#[derive(Debug, Error)]
pub(crate) enum SelectionError {
    #[error(transparent)]
    Route(Box<MessagesCallError>),
    #[error(transparent)]
    Router(#[from] Box<RouterError>),
    #[error(transparent)]
    Deployment(#[from] CallError),
    #[error("the request does not convert: {}", class_message(.0))]
    Convert(Box<ErrorClass>),
}

// a route that dials its own provider: the route_request branch it takes, then the router's pick
pub(crate) struct DialCall<'call> {
    pub(crate) route_type: &'static str,
    pub(crate) model: &'call str,
    pub(crate) data: &'call Object,
    pub(crate) caller: Option<&'call UserAPIKeyAuth>,
}

// the pick, with the request as the router's filters left it and the row's credentials loaded
pub(crate) struct Served {
    pub(crate) row: Deployment,
    pub(crate) deployment: ChatDeployment,
    pub(crate) request: RequestMap,
}

// _responses_ws_failure_frame's status and text: an unknown model keeps its HTTPException text, a fully blocked one its 403
pub(crate) fn websocket_failure(error: SelectionError) -> Failure {
    let (status, message) = match error {
        SelectionError::Route(refused) => {
            let message = if let MessagesCallError::NotFound(missing) = refused.as_ref() {
                format!("400: {{'error': '{missing}'}}")
            } else {
                refused.to_string()
            };
            (refused.status(), message)
        }
        SelectionError::Router(failed) => (
            failed.class.metadata().status_code,
            class_message(&failed.class),
        ),
        other @ (SelectionError::Deployment(_) | SelectionError::Convert(_)) => {
            (500_u16, other.to_string())
        }
    };
    Failure {
        status: Status::Integer(i64::from(status)),
        message,
    }
}

// async_get_available_deployment over the request kwargs, then the row's litellm_credential_name, as _update_kwargs_with_deployment reads it
pub(crate) async fn routed_row(
    state: &ServerState,
    calls: &RouterCalls,
    model: &str,
    request: &RequestMap,
    caller: Option<&UserAPIKeyAuth>,
) -> Result<Deployment, RouterError> {
    let selection = Selection(model, &Json::Null, None, request, caller, None);
    let mut row = calls.completion.parts.routing.select(&selection).await?;
    load_credentials(state, &mut row.litellm_params);
    Ok(row)
}

// route_request's steps and plan, then _ageneric_api_call_with_fallbacks' pick with the edits its filters make to the kwargs, and _update_kwargs_with_deployment: the row's tools first, then the router's default params
pub(crate) async fn served(
    state: &Arc<ServerState>,
    calls: &RouterCalls,
    call: DialCall<'_>,
) -> Result<Served, SelectionError> {
    let refused = |error: MessagesCallError| SelectionError::Route(Box::new(error));
    let mock_allowed = state.config.sections.mock_testing_params.allowed;
    let stepped = shared_steps(call.route_type, call.data, mock_allowed)
        .map_err(|error| refused(MessagesCallError::Steps(error)))?;
    let plan = route_plan(state, calls, call.route_type, &stepped, call.caller);
    Box::pin(plan).await.map_err(refused)?;
    let kwargs = overridden(state, &call, stepped);
    let mut request: RequestMap =
        converted(&kwargs).map_err(|class| SelectionError::Convert(Box::new(class)))?;
    let mut messages = request.get("messages").cloned().unwrap_or(Json::Null);
    let selection = Selection(call.model, &messages, None, &request, call.caller, None);
    let routing = &calls.completion.parts.routing;
    let picked = routing.select_editing(&selection).await;
    let mut row = picked.map_err(Box::new)?.apply(&mut request, &mut messages);
    let updated = calls
        .deployments
        .update(&row, &mut request, GENERIC_FUNCTION);
    updated.map_err(Box::new)?;
    let deployment = row_deployment(state, calls, &row, &request)?;
    load_credentials(state, &mut row.litellm_params);
    Ok(Served {
        row,
        deployment,
        request,
    })
}

// route_request's override branch, which comes after the api_key, api_base and user_config branches, merges the key's router settings into the kwargs; merge_overrides itself skips a request without them
fn overridden(state: &ServerState, call: &DialCall<'_>, mut stepped: Object) -> Object {
    let proxy_admin = call.caller.is_some_and(auth_is_proxy_admin);
    let user_model = state.shared.cli.user_model.as_deref();
    let input = route_input(call.route_type, &stepped, proxy_admin, user_model);
    if !input.has_api_key_or_base.0 && !input.has_user_config.0 {
        merge_overrides(&mut stepped);
    }
    stepped
}

// the router attempt's kwargs for the row, with the startup marker its clients stamp before the row's credentials load
pub(crate) fn row_deployment(
    state: &ServerState,
    calls: &RouterCalls,
    row: &Deployment,
    request: &RequestMap,
) -> Result<ChatDeployment, CallError> {
    let router = state.shared.router.get();
    let marker = router.map(|live| startup_marker(&state.config, &live, row, request));
    let mut attempt = row.litellm_params.clone();
    load_credentials(state, &mut attempt);
    attempt.insert(
        "model_info".to_owned(),
        Json::Object(row.model_info.clone()),
    );
    attempt.extend(marker);
    calls.picker.pick(&attempt)
}

// route_request before any call, after the model read-through had its turn: the batch branch, the refusals and an A2A agent's registry checks
pub(crate) async fn route_plan(
    state: &Arc<ServerState>,
    calls: &RouterCalls,
    route_type: &'static str,
    data: &Object,
    caller: Option<&UserAPIKeyAuth>,
) -> Result<(), MessagesCallError> {
    let model = data.get("model").and_then(JsonValue::as_str);
    let reader = state.model_read_through.read_through.as_deref();
    let server = Arc::clone(state);
    let owned_calls = calls.clone();
    let body = data.clone();
    let key = caller.cloned();
    // the AsyncFn bound cannot prove Send for a captured reference, so each attempt owns its reads
    let attempt = move || {
        let routed_server = Arc::clone(&server);
        let routed_calls = owned_calls.clone();
        let routed_body = body.clone();
        let routed_key = key.clone();
        async move {
            let planned = Planned {
                state: &routed_server,
                calls: &routed_calls,
                route_type,
                caller: routed_key.as_ref(),
            };
            Box::pin(planned.check(&routed_body)).await
        }
    };
    route_with_read_through(model, reader, attempt).await
}

struct Planned<'plan> {
    state: &'plan ServerState,
    calls: &'plan RouterCalls,
    route_type: &'static str,
    caller: Option<&'plan UserAPIKeyAuth>,
}

impl Planned<'_> {
    // _route_request_single_attempt's branches up to the call it would return, which no caller of this plan awaits
    async fn check(&self, data: &Object) -> Result<(), MessagesCallError> {
        let shared = &self.state.shared;
        let proxy_admin = self.caller.is_some_and(auth_is_proxy_admin);
        let user_model = shared.cli.user_model.as_deref();
        let input = route_input(self.route_type, data, proxy_admin, user_model);
        let routing = shared
            .router_views
            .current()
            .map(|_| calls_routing(self.route_type, Arc::clone(&shared.router), self.calls));
        let batch = input
            .model
            .as_deref()
            .is_some_and(|name| name.contains(','));
        // route_request's comma-separated acompletion branch comes before every model lookup
        if batch && routing.is_some() && self.route_type == ACOMPLETION {
            return Ok(());
        }
        match plan_messages_route(&input, routing.as_deref()) {
            MessagesRoute::NotFound => {
                Err(MessagesCallError::NotFound(ProxyModelNotFoundError::new(
                    route_endpoint(self.route_type).unwrap_or(self.route_type),
                    input.model.as_deref().unwrap_or_default(),
                    true,
                )))
            }
            MessagesRoute::Blocked => Err(MessagesCallError::Blocked),
            MessagesRoute::MissingModel => Err(MessagesCallError::MissingModel),
            MessagesRoute::A2aAgent => Box::pin(self.agent(data)).await,
            MessagesRoute::Router { .. } | MessagesRoute::Direct | MessagesRoute::UserConfig => {
                Ok(())
            }
        }
    }

    // route_a2a_agent_request's registry, permission and URL checks; the provider call it returns is never made
    async fn agent(&self, data: &Object) -> Result<(), MessagesCallError> {
        let agents = AgentRoute {
            services: self.state.jwt_team_authorization.agents.clone(),
            key: self.caller.cloned(),
            bridge: Arc::new(Unawaited),
        };
        match Box::pin(agents.route(self.route_type, data.clone())).await {
            Some(Err(refused)) => Err(refused),
            Some(Ok(_)) | None => Ok(()),
        }
    }
}

struct Unawaited;

#[async_trait]
impl MessagesDispatch for Unawaited {
    async fn dispatch(
        &self,
        _data: Object,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        Ok(MessagesOutcome::Message {
            body: Object::new(),
            hidden: Object::new(),
        })
    }
}
