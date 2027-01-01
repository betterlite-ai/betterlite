use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;

use super::{HandlerHooks, handler_error};
use crate::api::rerank_routes::RerankHooks;
use crate::api::rerank_routes::failure::RerankFailure;
use crate::api::rerank_routes::success::object_of;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};

#[async_trait]
impl RerankHooks for HandlerHooks {
    async fn pre_call_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: RequestData,
        call_type: CallType,
    ) -> Result<RequestData, ProxyHookError> {
        let mut sent: JsonMap = convert(&data)?;
        self.pre_call(key, &mut sent, call_type)
            .await
            .map_err(handler_error)?;
        convert(&sent)
    }

    async fn post_call_failure_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: &RequestData,
        failure: &RerankFailure,
    ) -> Option<HttpException> {
        let held = object_of(data);
        let error = match failure.status_code {
            Some(status) if failure.is_http_exception => ProxyHookError::Http {
                status,
                // RerankFailure::http_exception formats the status into the response message.
                detail: failure
                    .message
                    .strip_prefix(&format!("{status}: "))
                    .unwrap_or(&failure.message)
                    .to_owned(),
            },
            Some(status) => ProxyHookError::Provider {
                status,
                message: failure.message.clone(),
            },
            None if failure.code.is_some() => {
                let id = held
                    .get("litellm_call_id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                ProxyHookError::from(failure.to_proxy_exception(id))
            }
            None => ProxyHookError::Other(failure.message.clone()),
        };
        self.failed(key, &held, &error).await;
        None
    }

    async fn update_request_status(&self, call_id: &str, status: RequestStatus) {
        if status == RequestStatus::Success {
            self.succeeded(call_id);
        }
    }
}
