use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::limits::body_text::body_text;

use super::Prepared;

// LiteLLM maps a Bedrock HTTP error through the shared exception taxonomy before the proxy renders it, so the provider body is dropped
pub(crate) fn mapped_failure(
    inner: &Prepared,
    mut reply: UpstreamResponse,
    provider: &str,
) -> UpstreamResponse {
    if reply.status < 400 {
        return reply;
    }
    // A decoding exception becomes an APIConnectionError without a provider response.
    let (text, status_code) = match body_text(&reply.headers, &reply.body) {
        Ok(text) => (text, Some(reply.status)),
        Err(error) => {
            reply.headers.clear();
            (error.to_string(), None)
        }
    };
    let raw = RawException {
        model: inner.completion.model.clone(),
        custom_llm_provider: provider.to_owned(),
        error_str: text.clone(),
        status_code,
        status_code_is_synthesized: false,
        message: Some(text),
        body: None,
        exception_type: String::new(),
    };
    let class = dispatch(&DispatchInput::Raw(Box::new(raw)), &inner.shared.redactor);
    let metadata = class.metadata();
    let mut error_type = metadata.error_type;
    if error_type == WireField::Null {
        error_type = WireField::Text(openai_error_type_for(metadata.status_code).to_owned());
    }
    let error = ErrorObject {
        message: format!("Bedrock service failure ({})", reply.status),
        error_type,
        param: WireField::Null,
        code: WireField::Text(metadata.status_code.to_string()),
    };
    for value in reply.headers.values_mut() {
        value.set_sensitive(true);
    }
    reply.status = metadata.status_code;
    reply.body = serde_json::to_vec(&ErrorResponse { error }).unwrap_or_default();
    reply
}
