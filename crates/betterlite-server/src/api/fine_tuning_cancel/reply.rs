use axum::Json;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Serialize;

use super::ports::{CancelError, CancelState};
use crate::auth::auth_resource_grants::denial_response;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::error_body::json_error;
use crate::pre_call::key::PreCallKey;

const MISSING_KEY: &str = "Authentication Error, No api key passed in.";
const AUTHENTICATION_ERROR: &str = "authentication_error";

#[derive(Serialize)]
struct DetailBody {
    detail: &'static str,
}

pub(super) fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(DetailBody {
            detail: "Method Not Allowed",
        }),
    )
        .into_response()
}

pub(super) fn unauthenticated() -> Response {
    json_error(
        StatusCode::UNAUTHORIZED,
        MISSING_KEY,
        AUTHENTICATION_ERROR,
        "401",
    )
}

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

pub(super) fn exception_response(exception: &ProxyException) -> Response {
    let mut response = denial_response(exception);
    let headers = exception.headers.iter().filter_map(|(name, value)| {
        Some((
            HeaderName::from_bytes(name.as_bytes()).ok()?,
            HeaderValue::from_bytes(value.as_bytes()).ok()?,
        ))
    });
    response.headers_mut().extend(headers);
    response
}

fn hidden_text(hidden: &JsonMap, key: &str) -> String {
    hidden
        .get(key)
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned()
}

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
