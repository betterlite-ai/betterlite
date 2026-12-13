use super::Routes;
use crate::api::response_tail::{finish_body, header_cost, header_input, logging_view};
use crate::api::vector_file_routes::failure::internal_error;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCallOutput;
use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json as Field;
use betterlite_openai::openai_base_config::Object;
use rust_decimal::Decimal;

pub(super) fn success(
    state: &Routes,
    key: &UserAPIKeyAuth,
    route: RouteType,
    prepared: &PreCallOutput,
    body: Field,
) -> Response {
    let Ok(view) = KeyHeaderView::from_key(key) else {
        return internal_error();
    };
    let Ok(mut response) = serde_json::to_value(body) else {
        return internal_error();
    };
    let empty = Object::new();
    let hidden = response
        .get("_hidden_params")
        .and_then(JsonValue::as_object)
        .unwrap_or(&empty);
    let PreCallOutput { data, logging } = prepared;
    let Ok((log, request)) = logging_view(prepared) else {
        return internal_error();
    };
    let cost = if route == RouteType::VectorStoreCreate {
        let zero = Decimal::new(0, 1);
        header_cost(&empty, data).or_else(|| Some(JsonValue::String(zero.to_string())))
    } else {
        header_cost(hidden, data)
    };
    let mut input = header_input(view, Some(&logging.litellm_call_id), hidden, &request, cost);
    input.logging = Some(log);
    input.version.clone_from(&state.version);
    let headers = custom_headers(&input, state.server.config.sections.detailed_timing);
    if let JsonValue::Object(fields) = &mut response {
        finish_body(fields, data);
    }
    (headers, Json(response)).into_response()
}
