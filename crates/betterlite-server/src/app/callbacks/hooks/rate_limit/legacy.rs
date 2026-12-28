use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::dynamic_limits::ports::DynamicLimitRouter;
use betterlite_rate_limit::dynamic_limits::rejection::DynamicLimitError;
use betterlite_rate_limit::dynamic_limits::{
    DynamicLimitRequest, DynamicRateLimitHandler, DynamicRateLimiterCache, PostCallRequest,
};

use super::LimiterInputs;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::proxy_logging::adapters::limiter::convert::{
    hidden_additional_headers, write_hidden_headers,
};
use crate::proxy_logging::adapters::limiter::error::{proxy_error, rate_limited_error};
use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;
use crate::proxy_logging::v3_limiter::hook_ports::router_ports::{
    HandleDeploymentSnapshot, HandleProviderResolution,
};
use crate::proxy_logging::v3_limiter::scripts::SystemLimiterClock;

pub const CLASS_NAME: &str = "_PROXY_DynamicRateLimitHandler";

// LiteLLM's async_post_call_success_hook only writes its headers on a ModelResponse
const CHAT_COMPLETION: &str = "chat.completion";

// _PROXY_DynamicRateLimitHandler as a proxy hook: the pre-call share check and the six debugging headers
pub struct LegacyDynamicHook {
    pub handler: DynamicRateLimitHandler,
}

// the arm's order: the handler over the internal usage cache first, then update_variables hands it the router
pub(crate) fn build(
    inputs: &LimiterInputs,
    llm_router: Arc<dyn DynamicLimitRouter>,
) -> LegacyDynamicHook {
    let mut handler = DynamicRateLimitHandler {
        internal_usage_cache: Arc::new(DynamicRateLimiterCache {
            cache: Arc::new(UsageCachePorts {
                cache: Arc::clone(&inputs.usage_cache),
            }),
            clock: Arc::new(SystemLimiterClock),
        }),
        llm_router: None,
        policy: inputs.policy.clone(),
        native: Arc::new(HandleProviderResolution {
            router: Arc::clone(&inputs.router),
        }),
        router: Some(Arc::new(HandleDeploymentSnapshot {
            router: Arc::clone(&inputs.router),
        })),
        tasks: inputs.tasks.clone(),
    };
    handler.update_variables(llm_router);
    LegacyDynamicHook { handler }
}

#[async_trait]
impl ProxyCallback for LegacyDynamicHook {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.post_call.success = true;
        hooks
    }

    fn class_name(&self) -> &str {
        CLASS_NAME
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
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let principal = principal_facts(user_api_key_dict)?;
        let request = DynamicLimitRequest {
            model: data.get("model").and_then(JsonValue::as_str),
            principal: &principal,
        };
        match self.handler.async_pre_call_hook(&request).await {
            Ok(()) => Ok(PreCallReturn::Unchanged),
            Err(DynamicLimitError::Rejected(limited)) => Err(rate_limited_error(&limited)),
            Err(error @ DynamicLimitError::Header(_)) => {
                Err(proxy_error(500, error.to_string(), BTreeMap::new()))
            }
        }
    }

    async fn post_call_success(
        &self,
        _data: &mut JsonMap,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        if response.get("object").and_then(JsonValue::as_str) != Some(CHAT_COMPLETION) {
            return Ok(None);
        }
        let hidden = response.get("_hidden_params");
        let listed_id = hidden.and_then(|params| params.get("model_id"));
        let Some(model_id) = listed_id.and_then(JsonValue::as_str).map(str::to_owned) else {
            tracing::error!(
                "dynamic_rate_limiter async_post_call_success_hook: the response has no model_id"
            );
            return Ok(None);
        };
        let principal = match user_api_key_dict {
            Some(auth) => principal_facts(auth)?,
            None => PrincipalFacts::default(),
        };
        let mut updated = response;
        let mut headers = hidden_additional_headers(&mut updated);
        let request = PostCallRequest {
            model_id: &model_id,
            principal: &principal,
        };
        self.handler
            .async_post_call_success_hook(&request, &mut headers)
            .await;
        if let Err(error) = write_hidden_headers(&mut updated, &headers) {
            tracing::warn!(%error, "the dynamic rate limiter headers could not be written");
        }
        Ok(Some(updated))
    }
}

// the key's serde form carries the token, the session alias and the metadata the priority is read from
fn principal_facts(auth: &UserAPIKeyAuth) -> Result<PrincipalFacts, ProxyHookError> {
    serde_json::to_value(auth)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            let message = format!("the authenticated key could not be read: {error}");
            proxy_error(500, message, BTreeMap::new())
        })
}
