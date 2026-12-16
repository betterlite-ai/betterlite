use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::sensitive_data_routing::identity::PrincipalIdentity;

use super::SensitiveRoutingHook;
use super::fields::{SessionPrincipal, key_read_error, routing_session_id};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::guardrails::hook_execution::sensitive_route::SensitiveRouting;

const CALLBACK_NAME: &str = "_PROXY_SensitiveDataRoutingHandler";

#[async_trait]
impl ProxyCallback for SensitiveRoutingHook {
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
        let session_id = routing_session_id(data);
        let identity = PrincipalIdentity {
            hashed_api_key: principal.hashed_api_key.as_deref(),
            user_id: principal.user_id.as_deref(),
            team_id: principal.team_id.as_deref(),
            org_id: principal.org_id.as_deref(),
        };
        self.handler
            .async_pre_call_hook(data, session_id.as_deref(), identity)
            .await
            .map_err(|error| ProxyHookError::Http {
                status: 500_u16,
                detail: error.to_string(),
            })?;
        Ok(PreCallReturn::Unchanged)
    }
}

#[async_trait]
impl SensitiveRouting for SensitiveRoutingHook {
    async fn set_session_routing(
        &self,
        session_id: &str,
        model: &str,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        guardrail_name: Option<&str>,
    ) {
        let principal = match user_api_key_dict {
            None => SessionPrincipal::default(),
            Some(auth) => match SessionPrincipal::try_from(auth) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "SensitiveDataRoutingHandler: the authenticated key could not be read, not storing the session routing"
                    );
                    return;
                }
            },
        };
        let identity = PrincipalIdentity {
            hashed_api_key: principal.hashed_api_key.as_deref(),
            user_id: principal.user_id.as_deref(),
            team_id: principal.team_id.as_deref(),
            org_id: principal.org_id.as_deref(),
        };
        self.handler
            .set_session_routing(session_id, model, identity, guardrail_name)
            .await;
    }
}
