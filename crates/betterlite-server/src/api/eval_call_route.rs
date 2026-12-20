use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::error::ModelBlockedError;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::pre_call::route_type::RouteType;
use crate::route_read_through::ModelNotFoundCause;

mod tests;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalCallKind {
    CreateEval,
    ListEvals,
    GetEval,
    UpdateEval,
    DeleteEval,
    CancelEval,
    CreateRun,
    ListRuns,
    GetRun,
    CancelRun,
    DeleteRun,
}

impl EvalCallKind {
    #[must_use]
    pub const fn route_type(self) -> RouteType {
        match self {
            Self::CreateEval => RouteType::CreateEval,
            Self::ListEvals => RouteType::ListEvals,
            Self::GetEval => RouteType::GetEval,
            Self::UpdateEval => RouteType::UpdateEval,
            Self::DeleteEval => RouteType::DeleteEval,
            Self::CancelEval => RouteType::CancelEval,
            Self::CreateRun => RouteType::CreateRun,
            Self::ListRuns => RouteType::ListRuns,
            Self::GetRun => RouteType::GetRun,
            Self::CancelRun => RouteType::CancelRun,
            Self::DeleteRun => RouteType::DeleteRun,
        }
    }

    #[must_use]
    pub fn endpoint(self) -> &'static str {
        route_endpoint(<&'static str>::from(self.route_type()))
            .unwrap_or_else(|| <&'static str>::from(self.route_type()))
    }
}

pub trait EvalDeployments: Send + Sync {
    fn credentials_for_id(&self, model_id: &str) -> Option<JsonMap>;
    fn group_params(&self, model_group: &str) -> Option<JsonMap>;
}

pub struct EvalCallRoute {
    deployments: Option<Arc<dyn EvalDeployments>>,
    blocked: Arc<dyn BlockedModels>,
    user_model: Option<String>,
}

impl EvalCallRoute {
    #[must_use]
    pub fn new(
        deployments: Option<Arc<dyn EvalDeployments>>,
        blocked: Arc<dyn BlockedModels>,
        user_model: Option<String>,
    ) -> Self {
        Self {
            deployments,
            blocked,
            user_model,
        }
    }

    pub fn prepare(
        &self,
        kind: EvalCallKind,
        data: JsonMap,
        team_id: Option<&str>,
    ) -> Result<JsonMap, EvalRouteError> {
        if data.contains_key("api_key") || data.contains_key("api_base") {
            if self.deployments.is_some() {
                return Err(missing_router_method(kind));
            }
            return Ok(data);
        }
        if data.contains_key("user_config") {
            return Err(missing_router_method(kind));
        }
        if data.contains_key("router_settings_override") {
            return self.apply_override(kind, data);
        }
        match &self.deployments {
            Some(deployments) => self.route_with_router(deployments.as_ref(), data, team_id),
            None => self.route_without_router(kind, data),
        }
    }

    fn apply_override(
        &self,
        kind: EvalCallKind,
        mut data: JsonMap,
    ) -> Result<JsonMap, EvalRouteError> {
        if self.deployments.is_some() {
            return Err(missing_router_method(kind));
        }
        let Some(JsonValue::Object(override_settings)) = data.remove("router_settings_override")
        else {
            return Ok(data);
        };
        for key in OVERRIDE_KEYS {
            if !data.contains_key(key)
                && let Some(value) = override_settings.get(key)
            {
                data.insert(key.to_owned(), value.clone());
            }
        }
        Ok(data)
    }

    fn route_with_router(
        &self,
        deployments: &dyn EvalDeployments,
        mut data: JsonMap,
        team_id: Option<&str>,
    ) -> Result<JsonMap, EvalRouteError> {
        let candidate = data
            .get("model")
            .and_then(JsonValue::as_str)
            .filter(|model| !model.is_empty());
        let Some(model) = candidate else {
            return Ok(data);
        };
        if self.blocked.all_blocked(model, team_id) {
            return Err(EvalRouteError::Blocked(ModelBlockedError {
                model: model.to_owned(),
            }));
        }
        let found = deployments
            .credentials_for_id(model)
            .filter(|credentials| !credentials.is_empty())
            .or_else(|| deployments.group_params(model));
        if let Some(entries) = found {
            data.extend(entries);
        }
        Ok(data)
    }

    fn route_without_router(
        &self,
        kind: EvalCallKind,
        data: JsonMap,
    ) -> Result<JsonMap, EvalRouteError> {
        if self.user_model.is_some() {
            return Ok(data);
        }
        let model = data.get("model").and_then(JsonValue::as_str).unwrap_or("");
        Err(EvalRouteError::NotFound(ProxyModelNotFoundError::new(
            kind.endpoint(),
            model,
            true,
        )))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EvalRouteError {
    #[error(transparent)]
    Blocked(#[from] ModelBlockedError),
    #[error(transparent)]
    NotFound(#[from] ProxyModelNotFoundError),
    #[error("'Router' object has no attribute '{route_type}'")]
    RouterMethodMissing { route_type: &'static str },
}

impl EvalRouteError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Blocked(_) => ModelBlockedError::STATUS.as_u16(),
            Self::NotFound(_) => ProxyModelNotFoundError::STATUS.as_u16(),
            Self::RouterMethodMissing { .. } => 400_u16,
        }
    }

    #[must_use]
    pub fn http_detail(&self) -> Option<JsonValue> {
        match self {
            Self::NotFound(not_found) => {
                let mut detail = JsonMap::new();
                detail.insert(
                    "error".to_owned(),
                    JsonValue::String(not_found.detail.error.clone()),
                );
                Some(JsonValue::Object(detail))
            }
            Self::Blocked(_) | Self::RouterMethodMissing { .. } => None,
        }
    }

    #[must_use]
    pub const fn error_type(&self) -> Option<&'static str> {
        match self {
            Self::Blocked(_) | Self::NotFound(_) => None,
            Self::RouterMethodMissing { .. } => Some("invalid_request_error"),
        }
    }

    #[must_use]
    pub const fn code(&self) -> Option<&'static str> {
        match self {
            Self::Blocked(_) | Self::NotFound(_) => None,
            Self::RouterMethodMissing { .. } => Some("400"),
        }
    }
}

impl ModelNotFoundCause for EvalRouteError {
    fn model_not_found(&self) -> Option<&ProxyModelNotFoundError> {
        match self {
            Self::NotFound(error) => Some(error),
            Self::Blocked(_) | Self::RouterMethodMissing { .. } => None,
        }
    }
}

fn missing_router_method(kind: EvalCallKind) -> EvalRouteError {
    EvalRouteError::RouterMethodMissing {
        route_type: <&'static str>::from(kind.route_type()),
    }
}
