use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;

use crate::fallback_attempts::error::FallbackError;
use crate::router_core::headers::Response;
use crate::router_predicates::JsonMap;
use crate::routing_retries::attempt::AttemptDispatch;

// One hop's request: the group it routes to and the kwargs the provider call sees, which the probe compares.
pub struct HopRequest {
    pub model_group: String,
    pub request: JsonMap,
}

// The caller's retry executor: async_function_with_retries built on an AttemptDispatch for this hop.
pub trait HopSource {
    type Dispatch<'hop>: AttemptDispatch<Response = Response> + Send
    where
        Self: 'hop;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop>;

    // the group's deployment count, which the retry trail records for the retry headers
    fn model_group_size(&self, model_group: &str) -> usize;
}

// What both target checks read besides the group: the hop's kwargs and the route's caller.
pub struct HopCheck<'hop> {
    pub request: &'hop JsonMap,
    // the key authentication resolved, never one the request body names
    pub caller: Option<&'hop UserAPIKeyAuth>,
}

// Router.fallback_access_check: a denial skips the target before any provider call.
#[async_trait]
pub trait FallbackAccessCheck: Send + Sync {
    async fn authorized(&self, model_group: &str, hop: &HopCheck<'_>) -> bool;
}

// Router.fallback_budget_check: an over-budget target is skipped before any provider call.
#[async_trait]
pub trait FallbackBudgetCheck: Send + Sync {
    async fn within_budget(&self, model_group: &str, hop: &HopCheck<'_>) -> bool;
}

// the handler name a Python kwargs value carries through its __name__, which the probe sends as text
#[must_use]
pub fn handler_name<'request>(request: &'request JsonMap, key: &str) -> Option<&'request str> {
    match request.get(key) {
        Some(Json::Text(name)) => Some(name),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// a request integer the caller passed explicitly; absent or null takes the caller's default
pub fn request_integer(request: &JsonMap, key: &'static str) -> Result<Option<i64>, FallbackError> {
    match request.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => {
            number
                .as_i64()
                .map(Some)
                .ok_or_else(|| FallbackError::InvalidField {
                    field: key.to_owned(),
                    expected: "an integer",
                })
        }
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(FallbackError::InvalidField {
                field: key.to_owned(),
                expected: "an integer",
            })
        }
    }
}
