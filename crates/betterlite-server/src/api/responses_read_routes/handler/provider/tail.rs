use std::sync::PoisonError;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;

use super::BodyResponse;
use super::hooked::provider_json;
use crate::api::response_tail::{finish_body, header_cost, header_input, header_view};
use crate::api::responses_read_routes::processor::ProviderBody;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::CustomHeadersInput;

// base_process_llm_request's tail: the custom headers, the guardrail information, then the headers hook over the body the client gets
pub(super) async fn answer(
    input: BodyResponse<'_>,
    body: &ProviderBody,
) -> Result<Response, ResponseRewriteError> {
    let mut sent = provider_json(body)?;
    let custom = headers_input(&input)?;
    let mut headers = custom_headers(&custom, input.state.detailed_timing);
    let data = &input.request_data;
    if let JsonValue::Object(fields) = &mut sent {
        finish_body(fields, data);
    }
    let hooks = &input.state.hooks;
    let hooked = hooks.response_headers(data, input.auth, &sent, input.request_headers);
    headers.extend(hooked.await);
    let mut response = Json(sent).into_response();
    response.headers_mut().extend(headers);
    Ok(response)
}

// get_custom_headers over the served model id and api base, the hooked hidden params and data, and the logging object
fn headers_input(input: &BodyResponse<'_>) -> Result<CustomHeadersInput, ResponseRewriteError> {
    let outcome = input.outcome;
    let data = &input.request_data;
    let cost = header_cost(&outcome.hidden, data);
    let key = input.key.headers.clone();
    let mut custom = header_input(key, Some(input.call_id), &outcome.hidden, data, cost);
    if !outcome.model_id.is_empty() {
        custom.model_id = Some(outcome.model_id.clone());
    }
    custom.api_base = Some(outcome.api_base.clone());
    custom.version = Some(input.state.version.clone());
    let held = input.logging.lock().unwrap_or_else(PoisonError::into_inner);
    custom.logging = Some(header_view(&held)?);
    drop(held);
    Ok(custom)
}
