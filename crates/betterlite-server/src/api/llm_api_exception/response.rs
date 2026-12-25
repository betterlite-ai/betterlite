use std::collections::BTreeMap;

use axum::Json;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use serde::Serialize;

use super::LlmApiAnswer;

const CALL_ID_HEADER: &str = "x-litellm-call-id";

impl LlmApiAnswer {
    // the route raises what the handler answered: openai_exception_handler takes a ProxyException, FastAPI's handler an HTTPException
    #[must_use]
    pub fn response(self, include_call_id_in_error_body: bool) -> Response {
        match self {
            Self::Proxy(exception) => failure_response(&exception, include_call_id_in_error_body),
            Self::Status(answer) => answer.into_response(),
        }
    }
}

// openai_exception_handler: {"error": with_call_id(exc.to_dict(), ..)} at int(exc.code), with exc.headers copied over
pub(crate) fn failure_response(
    exception: &ProxyException,
    include_call_id_in_error_body: bool,
) -> Response {
    let call_id = exception.headers.get(CALL_ID_HEADER).map(String::as_str);
    let mut response = (
        status_code(&exception.code),
        Json(ErrorEnvelope {
            error: ErrorBody {
                body: exception.to_body(),
                litellm_call_id: error_body_call_id(include_call_id_in_error_body, call_id)
                    .map(str::to_owned),
            },
        }),
    )
        .into_response();
    insert_headers(response.headers_mut(), &exception.headers);
    response
}

#[derive(Serialize)]
pub(crate) struct ErrorBody {
    #[serde(flatten)]
    pub(crate) body: ProxyErrorBody,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) litellm_call_id: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct ErrorEnvelope {
    pub(crate) error: ErrorBody,
}

// a code that is not an HTTP status has no response to name, so it answers the generic 500
fn status_code(code: &str) -> StatusCode {
    code.parse::<u16>()
        .ok()
        .and_then(|status| StatusCode::from_u16(status).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn insert_headers(target: &mut HeaderMap, source: &BTreeMap<String, String>) {
    for (name, text) in source {
        let Ok(header_name) = HeaderName::try_from(name.as_str()) else {
            tracing::warn!(header = %name, "response header name cannot be forwarded");
            continue;
        };
        let Ok(header_value) = HeaderValue::from_str(text) else {
            tracing::warn!(header = %name, "response header value cannot be forwarded");
            continue;
        };
        target.insert(header_name, header_value);
    }
}
