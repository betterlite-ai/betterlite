use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersError, CustomHeadersInput, KeyHeaderView};
use crate::error_body::denial_response;
use crate::error_body::json_error;

const MISSING_KEY: &str = "Authentication Error, No api key passed in.";
const AUTHENTICATION_ERROR: &str = "authentication_error";

pub(super) fn unauthenticated() -> Response {
    json_error(
        StatusCode::UNAUTHORIZED,
        MISSING_KEY,
        AUTHENTICATION_ERROR,
        "401",
    )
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

// get_custom_headers reads the call id from the request data, so a route without one passes None
pub(super) fn success_headers(
    version: &str,
    detailed_timing: DetailedTiming,
    auth: &UserAPIKeyAuth,
    hidden: &JsonMap,
    call_id: Option<&str>,
) -> Result<HeaderMap, CustomHeadersError> {
    let key = KeyHeaderView::from_key(auth)?;
    let model_region = key.allowed_model_region.clone().unwrap_or_default();
    let input = CustomHeadersInput {
        key,
        call_id: call_id.map(str::to_owned),
        model_id: Some(hidden_text(hidden, "model_id")),
        cache_key: Some(hidden_text(hidden, "cache_key")),
        api_base: Some(hidden_text(hidden, "api_base")),
        version: Some(version.to_owned()),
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
    Ok(custom_headers(&input, detailed_timing))
}
