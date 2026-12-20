mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::QUEUE_CHAT;
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::invitation_routes::state::QueueFailureHook;
use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::state::route_hooks::post_call_failure_hook;
use crate::proxy_logging::state::{FailureCall, ProxyLogging};
use crate::proxy_router::handle::RouterHandle;

pub(super) struct FailureHook {
    pub(super) logging: Arc<ProxyLogging>,
    pub(super) router: Arc<RouterHandle>,
}

fn failure_key(data: &JsonMap) -> FailureKey {
    let metadata = data.get("metadata");
    FailureKey {
        request_route: Some(QUEUE_CHAT.to_owned()),
        team_id: metadata
            .and_then(|value| value.get("user_api_key_team_id"))
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        logged_key_metadata: metadata
            .and_then(|value| value.get("user_api_key_metadata"))
            .and_then(JsonValue::as_object)
            .cloned()
            .unwrap_or_default(),
    }
}

#[async_trait]
impl QueueFailureHook for FailureHook {
    async fn post_call_failure(
        &self,
        caller: &Principal,
        exception: &ProxyException,
        request_data: &JsonMap,
    ) -> Option<ProxyException> {
        // B8599 maps scheduler failures to 400, but an empty live handle is the proxy's 500.
        let mut failure = exception.clone();
        if request_data.contains_key("proxy_server_request") && self.router.get().is_none() {
            CommonProxyErrors::NoLlmRouter
                .as_str()
                .clone_into(&mut failure.message);
            "500".clone_into(&mut failure.code);
        }
        let auth = default_management_auth(caller.source_key.0.as_ref())
            .inspect_err(|error| tracing::error!(%error, "cannot build queue failure context"))
            .ok()?;
        let mut data = request_data.clone();
        data.remove("proxy_server_request");
        let error = ProxyHookError::from(failure.clone());
        let call = FailureCall {
            key: failure_key(&data),
            request_data: &mut data,
            error: &error,
            auth: &auth,
            error_type: None,
            route: Some(QUEUE_CHAT),
            traceback: None,
            logging: None,
        };
        if let Some(replacement) = post_call_failure_hook(&self.logging, call).await {
            failure.message = replacement.detail;
            failure.code = replacement.status.to_string();
        }
        (failure != *exception).then_some(failure)
    }
}
