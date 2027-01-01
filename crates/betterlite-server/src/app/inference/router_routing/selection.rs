use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};

use super::agents::AgentRoute;
use super::calls_routing;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_calls::realtime_executors::credential_order::load_credentials;
use crate::app::inference::router_completion::chat_target::startup_marker;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::plan::{MessagesRoute, plan_messages_route, route_input};
use crate::route_read_through::route_with_read_through;
use crate::state::ServerState;

const ACOMPLETION: &str = "acompletion";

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
