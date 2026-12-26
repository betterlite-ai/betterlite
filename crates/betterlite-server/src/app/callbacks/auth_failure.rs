mod tests;

use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::route_hooks::post_call_failure_hook;
use crate::proxy_logging::state::{FailureCall, ProxyLogging};
use crate::state::ServerState;
use crate::state::auth_errors::AuthFailureHook;

// user_api_key_auth's exception handler awaits proxy_logging_obj.post_call_failure_hook on every rejection
pub struct ProxyAuthFailureHook {
    pub logging: Arc<ProxyLogging>,
}

#[async_trait]
impl AuthFailureHook for ProxyAuthFailureHook {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        // a request body of JSON values always encodes, so this error never reaches a client
        let mut request_data = serde_json::to_value(call.request_data)
            .and_then(serde_json::from_value::<JsonMap>)
            .map_err(|_unencodable| HookError::Raised)?;
        let error = raised(call.original);
        let hook = FailureCall {
            request_data: &mut request_data,
            error: &error,
            auth: call.identity,
            key: FailureKey {
                request_route: Some(call.route.to_owned()),
                team_id: team_id(call.identity).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            error_type: Some(call.error_type),
            route: Some(call.route),
            traceback: None,
            logging: None,
        };
        // a callback's HTTPException replaces the rejection, and _as_proxy_exception reads it like any other
        let replacement = post_call_failure_hook(&self.logging, hook).await;
        Ok(replacement.map(|raised| AuthFailure::Http {
            detail: raised.detail,
            param: None,
            status_code: raised.status,
            invalid_virtual_key: false,
        }))
    }
}

// the callbacks get the exception user_api_key_auth raised; the kinds ProxyHookError has no variant for go as their ProxyException
fn raised(failure: &AuthFailure) -> ProxyHookError {
    match failure {
        AuthFailure::Http {
            detail,
            status_code,
            ..
        } => ProxyHookError::Http {
            status: *status_code,
            detail: detail.clone(),
        },
        AuthFailure::Database(_) | AuthFailure::Other { .. } => {
            ProxyHookError::Other(failure.to_string())
        }
        AuthFailure::Proxy { .. }
        | AuthFailure::BudgetExceeded { .. }
        | AuthFailure::ModelAccessDenied { .. } => {
            ProxyHookError::from(as_proxy_exception(failure).exception().clone())
        }
    }
}

// until start runs, every rejection is answered as raised
pub fn install(state: &ServerState) {
    let hook = ProxyAuthFailureHook {
        logging: Arc::clone(&state.shared.proxy_logging),
    };
    *state
        .auth_errors
        .hook
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(hook));
}
