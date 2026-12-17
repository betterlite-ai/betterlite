use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::rejection_provider::DeploymentSnapshot;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use betterlite_auth::virtual_key_routes::caller::RouteCaller;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::session_iteration_limits::{
    DEFAULT_TTL_SECONDS, TTL_VARIABLE, max_iterations_ttl,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limit_window_store::CounterCache;
use betterlite_rate_limit::session_iteration_limits::error::SessionIterationLimitError;
use betterlite_rate_limit::session_iteration_limits::{KeyIterations, SessionIterationHandler};
use indexmap::IndexMap;

use super::ports::{HandleDeploymentSnapshot, HandleProviderResolution};
use super::script::iteration_script;
use crate::auth::auth_headers::lowercased_headers;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;
use crate::proxy_router::handle::RouterHandle;

const CALLBACK_NAME: &str = "_PROXY_MaxIterationsHandler";
const RATE_LIMITED_ERROR_TYPE: &str = "throttling_error";

pub(super) struct MaxIterationsHandler {
    handler: SessionIterationHandler,
    agents: Arc<AgentRegistry>,
    deployments: HandleDeploymentSnapshot,
}

impl MaxIterationsHandler {
    pub(super) fn new(
        usage_cache: Arc<DualCache<LocalMemoryOps>>,
        router: Arc<RouterHandle>,
        agents: Arc<AgentRegistry>,
        environment: &dyn EnvironmentLookup,
    ) -> Self {
        let ttl = iterations_ttl(environment.lookup(TTL_VARIABLE).as_deref());
        let script = iteration_script(&usage_cache);
        let cache: Arc<dyn CounterCache> = Arc::new(UsageCachePorts { cache: usage_cache });
        let resolver = HandleProviderResolution {
            router: Arc::clone(&router),
        };
        let handler = SessionIterationHandler::new(cache, script, ttl, Box::new(resolver));
        Self {
            handler,
            agents,
            deployments: HandleDeploymentSnapshot { router },
        }
    }
}

#[async_trait]
impl ProxyCallback for MaxIterationsHandler {
    fn overrides(&self) -> HookOverrides {
        super::PRE_CALL_OVERRIDES
    }

    fn class_name(&self) -> &'static str {
        CALLBACK_NAME
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn pre_call(
        &self,
        auth: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let agent_id = source_identity(auth).agent_id;
        let metadata = RouteCaller::of_key(auth).metadata;
        let key = KeyIterations { agent_id, metadata };
        let request = iterations_request(data);
        let deployments: &dyn DeploymentSnapshot = &self.deployments;
        self.handler
            .async_pre_call_hook(self.agents.as_ref(), Some(deployments), key, &request)
            .await
            .map_err(|error| iterations_error(&error))?;
        Ok(PreCallReturn::Unchanged)
    }
}

pub(super) fn iterations_ttl(raw: Option<&str>) -> Duration {
    match max_iterations_ttl(raw) {
        Ok(ttl) => ttl,
        Err(error) => {
            tracing::warn!(
                error = %error,
                default_seconds = DEFAULT_TTL_SECONDS,
                "MaxIterationsHandler: LITELLM_MAX_ITERATIONS_TTL is not a valid TTL, using the default"
            );
            Duration::from_secs(DEFAULT_TTL_SECONDS)
        }
    }
}

pub(super) fn iterations_request(data: &JsonMap) -> Json {
    let mut fields = IndexMap::new();
    if let Some(JsonValue::String(model)) = data.get("model") {
        let _previous_model = fields.insert("model".to_owned(), Json::Text(model.clone()));
    }
    for bucket_name in ["metadata", "litellm_metadata"] {
        let Some(JsonValue::Object(bucket)) = data.get(bucket_name) else {
            continue;
        };
        let Some(session_id) = bucket.get("session_id") else {
            continue;
        };
        let value = match session_id {
            JsonValue::String(text) => Json::Text(text.clone()),
            JsonValue::Number(number) => Json::Number(number.clone()),
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Array(_) | JsonValue::Object(_) => {
                continue;
            }
        };
        let mut bucket_fields = IndexMap::new();
        let _previous_session = bucket_fields.insert("session_id".to_owned(), value);
        let _previous_bucket = fields.insert(bucket_name.to_owned(), Json::Object(bucket_fields));
    }
    Json::Object(fields)
}

pub(super) fn iterations_error(error: &SessionIterationLimitError) -> ProxyHookError {
    match error {
        SessionIterationLimitError::Exceeded(limited) => {
            ProxyHookError::Proxy(Box::new(rate_limited_exception(limited.as_ref())))
        }
        invalid @ (SessionIterationLimitError::IterationsJson { .. }
        | SessionIterationLimitError::InvalidAgentIterations { .. }
        | SessionIterationLimitError::InvalidKeyIterations
        | SessionIterationLimitError::LocalCount(_)
        | SessionIterationLimitError::Rejection(_)) => ProxyHookError::Http {
            status: 500_u16,
            detail: invalid.to_string(),
        },
    }
}

fn rate_limited_exception(limited: &ProxyRateLimitError) -> ProxyException {
    let headers: BTreeMap<String, String> = limited
        .headers
        .as_ref()
        .map_or_else(BTreeMap::new, lowercased_headers);
    ProxyException::new(ProxyExceptionInit {
        message: limited.message.clone(),
        error_type: String::from(RATE_LIMITED_ERROR_TYPE),
        param: None,
        code: ExceptionCode::Status(429_i64),
        headers,
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
