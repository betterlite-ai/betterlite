use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::passthrough::EndpointType;
use crate::proxy_logging::ports::{DuringCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::{FailureCall, ProxyLogging};

impl ProxyLogging {
    // the installed hook service and the capabilities of today's callbacks, when one is set
    async fn hook_service(&self) -> Option<(Arc<dyn ProxyHooks>, Arc<CallbackCapabilities>)> {
        let hooks = self.installed_hooks()?;
        let callbacks = self.callbacks().await;
        let capabilities = self.core.capability_cache.capabilities(&callbacks);
        Some((hooks, capabilities))
    }

    pub async fn pre_call_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: Option<JsonMap>,
        call_type: CallType,
        endpoint_type: EndpointType,
    ) -> Result<Option<JsonMap>, ProxyHookError> {
        let Some(hooks) = self.installed_hooks() else {
            return Ok(data);
        };
        let callbacks = self.callbacks().await;
        hooks
            .pre_call_hook(key, data, call_type, endpoint_type, &callbacks)
            .await
    }

    pub async fn during_call_hook(
        &self,
        data: &mut JsonMap,
        key: &UserAPIKeyAuth,
        call_type: CallType,
    ) -> Result<(), ProxyHookError> {
        match self.hook_service().await {
            Some((hooks, capabilities)) => {
                hooks
                    .during_call_hook(DuringCall {
                        data,
                        key,
                        call_type,
                        capabilities: capabilities.as_ref(),
                    })
                    .await
            }
            None => Ok(()),
        }
    }

    pub async fn post_call_success_hook(
        &self,
        data: &mut JsonMap,
        key: &UserAPIKeyAuth,
        response: JsonValue,
    ) -> Result<JsonValue, ProxyHookError> {
        let Some((hooks, capabilities)) = self.hook_service().await else {
            return Ok(response);
        };
        hooks
            .post_call_success_hook(SuccessCall {
                data,
                key,
                response,
                capabilities: capabilities.as_ref(),
            })
            .await
    }

    // ast-grep-ignore: no-long-names - the name LiteLLM's route calls it by
    pub async fn post_call_response_headers_hook(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        response: &JsonValue,
        request_headers: Option<&BTreeMap<String, String>>,
    ) -> BTreeMap<String, String> {
        if let Some((hooks, capabilities)) = self.hook_service().await {
            return hooks
                .post_call_response_headers_hook(
                    data,
                    key,
                    response,
                    request_headers,
                    &capabilities,
                )
                .await;
        }
        BTreeMap::new()
    }

    pub async fn post_call_failure_hook(&self, call: FailureCall<'_>) -> Option<HttpException> {
        let hooks = self.installed_hooks()?;
        let callbacks = self.callbacks().await;
        let FailureCall {
            request_data,
            error,
            auth,
            key,
            error_type,
            route,
            traceback,
            logging,
        } = call;
        hooks
            .post_call_failure_hook(FailureHookInput {
                request_data,
                error,
                auth,
                key,
                error_type,
                route,
                traceback,
                logging,
                callbacks: &callbacks,
            })
            .await
    }

    // LiteLLM's method awaits the write and its callers wrap it in create_task
    pub async fn update_request_status(&self, call_id: &str, status: RequestStatus) {
        let writer = self
            .request_status_writer
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(writer) = writer else {
            return;
        };
        writer.update_request_status(call_id, status).await;
    }
}
