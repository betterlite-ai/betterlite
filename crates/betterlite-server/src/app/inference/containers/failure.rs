use axum::http::request::Parts;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_router_calls::types::{ContainerCallError, ContainerSdkError};
use betterlite_core::dispatch::container_call::error::ContainerEntryError;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object;

use super::input::fields as original_fields;
use super::{ContainerRequests, FailedPage, VERSION};
use crate::api::container_file_requests::{ContainerRequestData, RequestFailure};
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, handle_llm_api_exception,
};
use crate::pre_call::failure::PreCallFailure;
use crate::routes::chat::call_hooks::failure::exception;

pub(super) fn rejected(error: &ContainerEntryError) -> PreCallFailure {
    if let ContainerEntryError::Call(ContainerCallError::Sdk(ContainerSdkError::Argument {
        key,
        ..
    })) = error
        && !matches!(key.as_str(), "reply" | "endpoint" | "litellm_call_id")
    {
        let mut bad = exception(error.to_string(), 400);
        bad.param = Some(key.clone());
        return PreCallFailure::Proxy(Box::new(bad));
    }
    let DispatchError::Rejected {
        status,
        error_type,
        param,
        message,
        ..
    } = error.rejected()
    else {
        return PreCallFailure::Proxy(Box::new(exception(error.to_string(), 500)));
    };
    let mut mapped = exception(message, status);
    mapped.error_type = error_type;
    mapped.param = param;
    PreCallFailure::Proxy(Box::new(mapped))
}

impl ContainerRequests {
    pub(super) async fn failed(
        &self,
        request: &Parts,
        key: &UserAPIKeyAuth,
        data: &ContainerRequestData,
        failure: RequestFailure,
    ) -> ProxyException {
        let fallback = match failure {
            RequestFailure::Process(source) => LlmApiFailure::from(source),
            other @ (RequestFailure::NotBytes { .. } | RequestFailure::NotJson { .. }) => {
                LlmApiFailure::from(exception(other.to_string(), 500))
            }
        };
        let saved = request
            .extensions
            .get::<FailedPage>()
            .and_then(|page| page.0.get());
        let (fields, caught) = saved
            .cloned()
            .unwrap_or_else(|| (original_fields(data).unwrap_or_default(), fallback));
        let id = fields
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let call = FailureCall {
            key,
            data: fields,
            call_id: id.as_deref(),
            model_id: None,
            version: Some(VERSION),
            redactor: &self.server.redactor,
            notices: &self.server.proxy_diagnostics.notices,
            timing: self.server.config.sections.detailed_timing,
            logging: None,
        };
        match handle_llm_api_exception(caught, call, &self.server.shared.proxy_logging).await {
            LlmApiAnswer::Proxy(mapped) => *mapped,
            LlmApiAnswer::Status(status) => exception(status.detail.to_string(), status.status),
        }
    }
}
