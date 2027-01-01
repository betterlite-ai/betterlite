use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;

use crate::app::inference::sdk_hooks::continuation::Direct;
use crate::route_read_through::{ModelNotFoundCause, ModelReadThrough};

pub mod agents;
pub mod batch;
pub mod cached;
pub mod outcome;
pub mod plan;
mod router_call;
pub mod steps;
mod stream_cache;
pub mod user_config;

mod tests;

use outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use plan::{MessagesRoute, MessagesRouteInput, plan_messages_route, route_input};
use router_call::{call_router, routing_missing};
use steps::{CallStepError, shared_steps};
use user_config::UserConfigRouting;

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
    pub user_config: Arc<dyn UserConfigRouting>,
}

pub struct MessagesCallSteps {
    route_type: &'static str,
    pub(crate) agents: Option<agents::AgentRoute>,
    dispatch: Arc<dyn MessagesDispatch>,
    routing: Option<Arc<dyn MessagesRouting>>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
    mock: MockTestingParams,
    user_model: Option<String>,
    user_config: Arc<dyn UserConfigRouting>,
}

impl MessagesCallSteps {
    #[must_use]
    pub fn new(route_type: &'static str, parts: MessagesCallParts) -> Self {
        Self {
            route_type,
            agents: None,
            dispatch: parts.dispatch,
            routing: parts.routing,
            read_through: parts.read_through,
            mock: parts.mock,
            user_model: parts.user_model,
            user_config: parts.user_config,
        }
    }

    // logging is the pre-call state the route shares with the provider call, so an xAI failure posts on it
    pub async fn call(
        &self,
        source: JsonMap,
        is_proxy_admin: bool,
        logging: Option<&Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        // the steps and the route input read only the request, so a read-through retry reuses them
        let mut data = shared_steps(self.route_type, &source, self.mock.allowed)?;
        let input = route_input(
            self.route_type,
            &data,
            is_proxy_admin,
            self.user_model.as_deref(),
        );
        if input.has_override.0 && !input.has_api_key_or_base.0 && !input.has_user_config.0 {
            merge_overrides(&mut data);
        }
        let plan = plan_messages_route(&input, self.routing.as_deref());
        let first = match self.run_plan(data.clone(), &input, plan, logging).await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let Some((model_name, read_through)) = input
            .model
            .as_deref()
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
            // the read-through has changed the router's models, so the plan is read again
            let retry = plan_messages_route(&input, self.routing.as_deref());
            self.run_plan(data, &input, retry, logging).await
        } else {
            Err(first)
        }
    }

    async fn run_plan(
        &self,
        data: JsonMap,
        input: &MessagesRouteInput,
        plan: MessagesRoute,
        logging: Option<&Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let direct = matches!(plan, MessagesRoute::Direct)
            || matches!(plan, MessagesRoute::Router { .. }) && input.skips_model_routing.0;
        if direct && let Some(route) = &self.agents {
            let port = Direct::Native(self.dispatch.as_ref(), logging);
            return port.call(&route.server, data).await;
        }
        match plan {
            MessagesRoute::Router {
                specific_deployment,
            } => {
                // router.py L7157-L7173: the Router's agent methods only default the provider and call the SDK function
                if input.skips_model_routing.0 {
                    return self.dispatch.dispatch(data, logging.cloned()).await;
                }
                let routing = self.routing.as_deref().ok_or_else(routing_missing)?;
                call_router(routing, data, input, specific_deployment, logging).await
            }
            MessagesRoute::Direct => self.dispatch.dispatch(data, logging.cloned()).await,
            MessagesRoute::A2aAgent => self.call_a2a(data, input).await,
            MessagesRoute::UserConfig => self.call_user_config(data, logging).await,
            MessagesRoute::Blocked => Err(MessagesCallError::Blocked),
            MessagesRoute::MissingModel => Err(MessagesCallError::MissingModel),
            MessagesRoute::NotFound => Err(self.not_found(input)),
        }
    }

    fn not_found(&self, input: &MessagesRouteInput) -> MessagesCallError {
        MessagesCallError::NotFound(ProxyModelNotFoundError::new(
            route_endpoint(self.route_type).unwrap_or(self.route_type),
            input.model.as_deref().unwrap_or_default(),
            true,
        ))
    }

    async fn call_user_config(
        &self,
        mut data: JsonMap,
        logging: Option<&Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        // data.pop("user_config"), so the provider request never carries it; the plan chose this arm because the key is there
        let config = data.remove("user_config").unwrap_or_default();
        self.user_config
            .route(self.route_type, config, data, logging.cloned())
            .await
    }

    async fn call_a2a(
        &self,
        data: JsonMap,
        input: &MessagesRouteInput,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let Some(routing) = self.routing.as_deref() else {
            return Err(routing_missing());
        };
        let Some(result) = routing
            .route_agent(data, self.agents.as_ref(), input.is_proxy_admin)
            .await
        else {
            return Err(self.not_found(input));
        };
        result
    }
}

// route_request's team branch: the team's own name for the model, unless the call brings its own key, base or router overrides
#[must_use]
pub fn team_model(routing: &dyn MessagesRouting, input: &MessagesRouteInput) -> Option<String> {
    if input.has_api_key_or_base.0 || input.has_override.0 || input.router_before_model.0 {
        return None;
    }
    routing.map_team_model(input.model.as_deref(), input.team_id.as_deref()?)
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

#[derive(Debug, Clone, PartialEq)]
pub struct CallFailure {
    pub status: Option<u16>,
    pub message: String,
    pub error_type: Option<String>,
    pub param: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<f64>,
    pub cooldown: Option<f64>,
    // the provider's response headers, which the answer falls back to when the failure has no headers of its own
    pub provider_headers: Option<Box<ResponseHeaders>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Context {
    pub status: u16,
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
pub enum MessagesCallError {
    #[error(transparent)]
    Steps(#[from] CallStepError),
    #[error("{}", .0.message)]
    Call(Box<CallFailure>),
    #[error(transparent)]
    Context(#[from] Context),
    #[error("litellm.PermissionDeniedError: Model is blocked")]
    Blocked,
    #[error("model is a required field")]
    MissingModel,
    #[error(transparent)]
    NotFound(#[from] ProxyModelNotFoundError),
}

impl MessagesCallError {
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::Steps(
                CallStepError::MissingParam { .. } | CallStepError::MockParamsDisabled { .. },
            )
            | Self::MissingModel
            | Self::NotFound(_) => 400,
            Self::Call(failure) => failure.status.unwrap_or(500),
            Self::Context(context) => context.status,
            Self::Blocked => 403,
        }
    }

    #[must_use]
    pub fn http_detail(&self) -> Option<JsonValue> {
        match self {
            Self::Steps(CallStepError::MockParamsDisabled { .. }) => {
                Some(error_body(self.to_string().as_str()))
            }
            Self::NotFound(not_found) => Some(error_body(not_found.detail.error.as_str())),
            Self::Steps(CallStepError::MissingParam { .. })
            | Self::Call(_)
            | Self::Context(_)
            | Self::Blocked
            | Self::MissingModel => None,
        }
    }
}

fn error_body(message: &str) -> JsonValue {
    let mut detail = JsonMap::new();
    detail.insert("error".to_owned(), JsonValue::String(message.to_owned()));
    JsonValue::Object(detail)
}

impl ModelNotFoundCause for MessagesCallError {
    fn model_not_found(&self) -> Option<&ProxyModelNotFoundError> {
        match self {
            Self::NotFound(error) => Some(error),
            Self::Steps(_)
            | Self::Call(_)
            | Self::Context(_)
            | Self::Blocked
            | Self::MissingModel => None,
        }
    }
}
