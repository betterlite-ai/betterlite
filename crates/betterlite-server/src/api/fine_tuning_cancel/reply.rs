use axum::Json;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::fine_tuning::job::FineTuneJob;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Serialize;

use super::ports::CancelError;
use super::state::CancelState;
use crate::auth::auth_resource_grants::denial_response;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::error_body::json_error;
use crate::pre_call::key::PreCallKey;

const MISSING_KEY: &str = "Authentication Error, No api key passed in.";
const AUTHENTICATION_ERROR: &str = "authentication_error";
const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

#[derive(Serialize)]
struct InternalBody {
    error: InternalError,
}

#[derive(Serialize)]
struct InternalError {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

#[derive(Serialize)]
struct DetailBody {
    detail: &'static str,
}

// a route that is not this handler's: the proxy answers 405 where the GET retrieve alias owns the path
pub(super) fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(DetailBody {
            detail: "Method Not Allowed",
        }),
    )
        .into_response()
}

// the auth stage runs before the handler; a router mounted without it still refuses the request here
pub(super) fn unauthenticated() -> Response {
    json_error(
        StatusCode::UNAUTHORIZED,
        MISSING_KEY,
        AUTHENTICATION_ERROR,
        "401",
    )
}

pub(super) fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody {
            error: InternalError {
                message: INTERNAL_MESSAGE,
                error_type: INTERNAL_TYPE,
            },
        }),
    )
        .into_response()
}

// B1100's own body refusal, with its request_body param and status instead of the handler's envelope
pub(super) fn body_error(error: &RequestBodyError) -> Response {
    let facts = error.facts();
    let body = ErrorResponse {
        error: ErrorObject {
            message: error.to_string(),
            error_type: WireField::Text(facts.error_type.to_owned()),
            param: WireField::Text(facts.param.to_owned()),
            code: WireField::Text(facts.code.to_owned()),
        },
    };
    let status = StatusCode::from_u16(facts.status).unwrap_or(StatusCode::BAD_REQUEST);
    (status, Json(body)).into_response()
}

// openai_exception_handler: the code becomes the status and the exception's headers ride along
pub(super) fn exception_response(exception: &ProxyException) -> Response {
    let mut response = denial_response(exception);
    for (name, value) in &exception.headers {
        let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) else {
            continue;
        };
        response.headers_mut().insert(header_name, header_value);
    }
    response
}

// the hidden model_id, cache_key and api_base, missing or non-text values counting as ""
fn hidden_text(hidden: &JsonMap, key: &str) -> String {
    hidden
        .get(key)
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned()
}

// get_custom_headers as the cancel handler calls it: no call id, logging object, request data or cost
pub(super) fn success_headers<K>(
    state: &CancelState<K>,
    auth: &UserAPIKeyAuth,
    hidden: &JsonMap,
) -> Result<HeaderMap, CancelError>
where
    K: PreCallKey,
{
    let key = KeyHeaderView::from_key(auth).map_err(|error| CancelError::Raised {
        class: "TypeError",
        message: error.to_string(),
        status: None,
    })?;
    let model_region = key.allowed_model_region.clone().unwrap_or_default();
    let input = CustomHeadersInput {
        key,
        call_id: None,
        model_id: Some(hidden_text(hidden, "model_id")),
        cache_key: Some(hidden_text(hidden, "cache_key")),
        api_base: Some(hidden_text(hidden, "api_base")),
        version: Some(state.version.clone()),
        model_region: Some(model_region),
        response_cost: None,
        hidden_params: JsonMap::new(),
        fastest_batch: None,
        request_data: JsonMap::new(),
        timeout: None,
        logging: None,
        read_timing_from_logging: true,
        extra: Vec::new(),
    };
    Ok(custom_headers(&input, state.detailed_timing))
}

pub(super) fn success(job: &FineTuneJob, headers: HeaderMap) -> Response {
    (headers, Json(job)).into_response()
}
