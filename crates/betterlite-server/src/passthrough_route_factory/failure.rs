use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::ports::CompletionService;

pub(super) const CALL_ID_FIELD: &str = "litellm_call_id";
pub(super) const CALL_ID_HEADER: &str = "x-litellm-call-id";

// openai_error_type(e, status) and the status as the ProxyException code, for the errors this module raises itself
pub(super) fn with_status(message: String, status: u16) -> Box<ProxyException> {
    Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}

// the handler's except block: post_call_failure_hook, the log line, and a ProxyException carrying the call id
pub(super) async fn rebuilt(
    service: &CompletionService,
    key: &UserAPIKeyAuth,
    call_id: &str,
    error: Box<ProxyException>,
    data: &JsonMap,
) -> Box<ProxyException> {
    service
        .runtime
        .post_call_failure_hook(key, &error, data)
        .await;
    tracing::warn!(message = %error.message, "the completion adapter call failed");
    with_call_id(error, call_id)
}

// getattr(e, "message", str(e)), openai_error_type(e, status), openai_error_param(e) and litellm_call_id_headers
fn with_call_id(error: Box<ProxyException>, call_id: &str) -> Box<ProxyException> {
    let status = error.code.parse::<u16>().unwrap_or(500_u16);
    let ProxyException {
        message,
        error_type,
        param,
        code: _code,
        headers: _headers,
        openai_code: _openai_code,
        provider_specific_fields: _provider_specific_fields,
    } = *error;
    let mapped = if error_type.is_empty() {
        openai_error_type_for(status).to_owned()
    } else {
        error_type
    };
    Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: mapped,
        param,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::from([(CALL_ID_HEADER.to_owned(), call_id.to_owned())]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}

// `hidden.get(name, None) or ""` over the declared string type
pub(super) fn hidden_text(hidden: &JsonMap, name: &str) -> Option<String> {
    hidden
        .get(name)
        .and_then(JsonValue::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}
