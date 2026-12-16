use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::rejection_provider::DeploymentSnapshot;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_budget::SuccessEvent;
use betterlite_auth::session_budget::error::SessionBudgetError;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::SessionBudgetHook;
use super::fields::{SessionPrincipal, key_read_error};
use crate::auth::auth_headers::lowercased_headers;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};

const CALLBACK_NAME: &str = "_PROXY_MaxBudgetPerSessionHandler";

#[async_trait]
impl ProxyCallback for SessionBudgetHook {
    fn overrides(&self) -> HookOverrides {
        super::pre_call_overrides()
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
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let principal = SessionPrincipal::try_from(user_api_key_dict).map_err(key_read_error)?;
        let request = request_json(data)?;
        let deployments: &dyn DeploymentSnapshot = &self.deployments;
        self.handler
            .async_pre_call_hook(
                self.agents.as_ref(),
                Some(deployments),
                principal.agent_id.as_deref(),
                &request,
            )
            .await
            .map_err(|error| budget_error(principal.agent_id.as_deref(), &error))?;
        Ok(PreCallReturn::Unchanged)
    }
}

#[async_trait]
impl CallbackLogger for SessionBudgetHook {
    fn callback_name(&self) -> &'static str {
        CALLBACK_NAME
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        let success = SuccessEvent {
            litellm_params: call.call_details.get("litellm_params"),
            response_cost: Some(event.payload.response_cost),
        };
        self.handler
            .async_log_success_event(self.agents.as_ref(), &success)
            .await;
        Ok(())
    }
}

fn request_json(data: &JsonMap) -> Result<Json, ProxyHookError> {
    serde_json::from_value(JsonValue::Object(data.clone())).map_err(|error| ProxyHookError::Http {
        status: 500_u16,
        detail: format!("the request could not be read as JSON: {error}"),
    })
}

pub(super) fn budget_error(agent_id: Option<&str>, error: &SessionBudgetError) -> ProxyHookError {
    match error {
        SessionBudgetError::Exceeded(limited) => {
            ProxyHookError::Proxy(Box::new(rate_limited_exception(limited.as_ref())))
        }
        invalid @ (SessionBudgetError::BudgetJson { .. }
        | SessionBudgetError::InvalidBudget { .. }) => ProxyHookError::Http {
            status: 500_u16,
            detail: invalid.to_string(),
        },
        SessionBudgetError::Rejection(rejection) => ProxyHookError::Http {
            status: 500_u16,
            detail: format!(
                "agent {} could not build the session budget rejection: {rejection}",
                agent_id.unwrap_or("unknown")
            ),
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
        error_type: String::from(openai_error_type_for(429_u16)),
        param: None,
        code: ExceptionCode::Status(429_i64),
        headers,
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
