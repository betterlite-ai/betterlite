use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::route_read_through::{ModelNotFoundCause as _, ModelReadThrough};

mod error;
pub mod outcome;
pub mod plan;
pub mod standalone;
pub mod steps;

mod tests;

pub use error::{CallFailure, Context, MessagesCallError};
use outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use plan::{MessagesRoute, MessagesRouteInput, RouteFlag, plan_messages_route, team_id_from_data};
use steps::{mock_params_disallowed, required_param_missing};

const OVERRIDE_KEYS: [&str; 8] = [
    "fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
    "num_retries",
    "timeout",
    "model_group_retry_policy",
    "routing_strategy",
    "enable_tag_filtering",
];

pub struct MessagesCallParts {
    pub dispatch: Arc<dyn MessagesDispatch>,
    pub routing: Option<Arc<dyn MessagesRouting>>,
    pub read_through: Option<Arc<dyn ModelReadThrough>>,
    pub mock: MockTestingParams,
    pub user_model: Option<String>,
}

pub struct MessagesCallSteps {
    route_type: &'static str,
    dispatch: Arc<dyn MessagesDispatch>,
    routing: Option<Arc<dyn MessagesRouting>>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
    mock: MockTestingParams,
    user_model: Option<String>,
}

impl MessagesCallSteps {
    #[must_use]
    pub fn new(route_type: &'static str, parts: MessagesCallParts) -> Self {
        Self {
            route_type,
            dispatch: parts.dispatch,
            routing: parts.routing,
            read_through: parts.read_through,
            mock: parts.mock,
            user_model: parts.user_model,
        }
    }

    // logging is the pre-call state the route shares with the provider call, so an xAI failure posts on it
    pub async fn call(
        &self,
        data: JsonMap,
        is_proxy_admin: bool,
        logging: Option<&Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let first = match self.attempt(&data, is_proxy_admin, logging).await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let Some((model_name, read_through)) = data
            .get("model")
            .and_then(JsonValue::as_str)
            .filter(|name| !name.is_empty())
            .zip(self.read_through.as_deref())
        else {
            return Err(first);
        };
        let retryable = first
            .model_not_found()
            // ast-grep-ignore: no-long-names - shared read-through flag
            .is_some_and(|not_found| not_found.retryable_with_model_read_through);
        if retryable && read_through.attempt_model(model_name).await {
            self.attempt(&data, is_proxy_admin, logging).await
        } else {
            Err(first)
        }
    }

    async fn attempt(
        &self,
        source: &JsonMap,
        is_proxy_admin: bool,
        logging: Option<&Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let mut data = source.clone();
        required_param_missing(self.route_type, &data)?;
        mock_params_disallowed(&data, self.mock.allowed)?;
        data.remove("enable_tag_filtering");
        let input = route_input(&data, is_proxy_admin, self.user_model.as_deref());
        let plan = plan_messages_route(&input, self.routing.as_deref());
        if input.has_override.0 && !input.has_api_key_or_base.0 && !input.has_user_config.0 {
            merge_overrides(&mut data);
        }
        self.run_plan(data, &input, plan, logging).await
    }

    async fn run_plan(
        &self,
        data: JsonMap,
        input: &MessagesRouteInput,
        plan: MessagesRoute,
        logging: Option<&Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        match plan {
            MessagesRoute::Router {
                specific_deployment,
            } => {
                let routing = self.routing.as_deref().ok_or_else(routing_missing)?;
                call_router(routing, data, input, specific_deployment, logging).await
            }
            MessagesRoute::Direct => self.dispatch.dispatch(data, logging.cloned()).await,
            MessagesRoute::A2aAgent => self.call_a2a(data, input).await,
            MessagesRoute::UserConfig => Err(MessagesCallError::UserConfig),
            MessagesRoute::Blocked => Err(MessagesCallError::Blocked),
            MessagesRoute::MissingModel => Err(MessagesCallError::MissingModel),
            MessagesRoute::NotFound => {
                Err(MessagesCallError::NotFound(ProxyModelNotFoundError::new(
                    route_endpoint(self.route_type).unwrap_or(self.route_type),
                    input.model.as_deref().unwrap_or_default(),
                    true,
                )))
            }
        }
    }

    async fn call_a2a(
        &self,
        data: JsonMap,
        input: &MessagesRouteInput,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let Some(routing) = self.routing.as_deref() else {
            return Err(routing_missing());
        };
        let Some(result) = routing.a2a_agent(data).await else {
            return Err(MessagesCallError::NotFound(ProxyModelNotFoundError::new(
                route_endpoint(self.route_type).unwrap_or(self.route_type),
                input.model.as_deref().unwrap_or_default(),
                true,
            )));
        };
        result
    }
}

async fn call_router(
    routing: &dyn MessagesRouting,
    mut data: JsonMap,
    input: &MessagesRouteInput,
    specific_deployment: bool,
    logging: Option<&Arc<Mutex<LoggingState>>>,
) -> Result<MessagesOutcome, MessagesCallError> {
    if !input.has_api_key_or_base.0
        && !input.has_override.0
        && let Some(team_id) = input.team_id.as_deref()
        && let Some(mapped) = routing.map_team_model(input.model.as_deref(), team_id)
    {
        data.insert("model".to_owned(), JsonValue::String(mapped));
    }
    routing
        .route_call(data, specific_deployment, logging.cloned())
        .await
}

fn route_input(
    data: &JsonMap,
    is_proxy_admin: bool,
    user_model: Option<&str>,
) -> MessagesRouteInput {
    MessagesRouteInput {
        model: data
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        has_model: data.contains_key("model"),
        team_id: team_id_from_data(data),
        is_proxy_admin,
        has_api_key_or_base: RouteFlag(
            data.contains_key("api_key") || data.contains_key("api_base"),
        ),
        has_user_config: RouteFlag(data.contains_key("user_config")),
        has_override: RouteFlag(data.contains_key("router_settings_override")),
        user_model: user_model.map(str::to_owned),
    }
}

pub fn merge_overrides(data: &mut JsonMap) {
    let Some(JsonValue::Object(settings)) = data.remove("router_settings_override") else {
        return;
    };
    for key in OVERRIDE_KEYS {
        if let Some(value) = settings.get(key)
            && !data.contains_key(key)
        {
            data.insert(key.to_owned(), value.clone());
        }
    }
}

fn routing_missing() -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status: None,
        message: "the route chose the router, but the request carries no routing port".to_owned(),
        error_type: None,
        param: None,
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
    }))
}
