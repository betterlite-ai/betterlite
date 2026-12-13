use std::collections::BTreeMap;

use crate::api::response_tail::{finish_body, header_cost, header_input, logging_view};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_file_routes::failure::internal_error;
use crate::api::vector_search_routes::Routes;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCallOutput;
use crate::sse_error_frames::ErrorFields;
use axum::Json;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_http_write::error::HeaderMap;
use betterlite_error::envelope::{WireField, allowed_response_headers};
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_models::decisions::Json as Field;
use betterlite_openai::openai_base_config::Object;

impl Routes {
    pub(in crate::api) fn error_request<'request>(
        &'request self,
        parts: &'request Parts,
    ) -> ErrorRequest<'request> {
        let settings = &self.server.config.sections.error_body_call_id;
        ErrorRequest {
            method: &parts.method,
            path: parts.uri.path(),
            headers: &parts.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: self.server.proxy_diagnostics.notices.as_ref(),
            include_call_id_in_error_body: settings.include_call_id_in_error_body,
        }
    }
}

pub(in crate::api) fn success(
    state: &Routes,
    key: &UserAPIKeyAuth,
    route: RouteType,
    prepared: &PreCallOutput,
    body: Field,
) -> Response {
    let Ok(mut response) = serde_json::to_value(body) else {
        return internal_error();
    };
    let Ok((log, request)) = logging_view(prepared) else {
        return internal_error();
    };
    let Ok(view) = KeyHeaderView::from_key(key) else {
        return internal_error();
    };
    let empty = Object::new();
    let hidden = response
        .get("_hidden_params")
        .and_then(JsonValue::as_object)
        .unwrap_or(&empty);
    let cost = response_cost(route, hidden, &prepared.data);
    let mut input = header_input(
        view,
        Some(&prepared.logging.litellm_call_id),
        hidden,
        &request,
        cost,
    );
    input.logging = Some(log);
    input.version.clone_from(&state.version);
    if let Some(fields) = response.as_object_mut() {
        finish_body(fields, &prepared.data);
    }
    (
        custom_headers(&input, state.server.config.sections.detailed_timing),
        Json(response),
    )
        .into_response()
}

pub(super) fn response_cost(route: RouteType, hidden: &Object, data: &Object) -> Option<JsonValue> {
    if route == RouteType::VectorStoreSearch {
        return header_cost(hidden, data);
    }
    let empty = Object::new();
    let source = if route == RouteType::VectorStoreCreate {
        &empty
    } else {
        hidden
    };
    header_cost(source, data).or_else(|| Some(JsonValue::from("0.0")))
}

pub(in crate::api) struct FailureReply<'reply> {
    pub(in crate::api) state: &'reply Routes,
    pub(in crate::api) key: &'reply UserAPIKeyAuth,
    pub(in crate::api) id: &'reply str,
}

pub(in crate::api) fn error_response(
    reply: &FailureReply<'_>,
    request: &Parts,
    failure: &ProviderFailure,
    source: Option<&HeaderMap>,
    provider_specific_fields: ErrorFields,
) -> Response {
    let mut headers = provider_headers(source);
    headers.extend(error_headers(reply));
    let status = if (400..=599).contains(&failure.status) {
        failure.status
    } else {
        500
    };
    let error_type =
        wire_text(&failure.error_type).unwrap_or_else(|| openai_error_type_for(status).to_owned());
    let exception = ProxyException::new(ProxyExceptionInit {
        message: failure.message.clone(),
        error_type,
        param: wire_text(&failure.param),
        code: ExceptionCode::Status(i64::from(status)),
        headers,
        openai_code: wire_text(&failure.code),
        provider_specific_fields,
    });
    proxy_exception_response(
        reply.state.error_request(request),
        ProxyFailure::Exception(&exception),
    )
}

fn provider_headers(source: Option<&HeaderMap>) -> BTreeMap<String, String> {
    let mut raw = BTreeMap::new();
    for (name, value) in source.into_iter().flatten() {
        if let Field::Text(text) = value {
            raw.insert(name.to_ascii_lowercase(), text.clone());
        }
    }
    let mut headers = allowed_response_headers(&BTreeMap::new(), &raw);
    if let Some(retry) = raw.remove("retry-after") {
        headers.insert("retry-after".to_owned(), retry);
    }
    headers
}

fn error_headers(reply: &FailureReply<'_>) -> BTreeMap<String, String> {
    let view = KeyHeaderView::from_key(reply.key).unwrap_or_default();
    let mut input = header_input(
        view,
        Some(reply.id),
        &Object::new(),
        &Object::new(),
        Some(JsonValue::from(0_i64)),
    );
    input.version.clone_from(&reply.state.version);
    input.read_timing_from_logging = false;
    custom_headers(&input, reply.state.server.config.sections.detailed_timing)
        .into_iter()
        .filter_map(|(name, value)| {
            Some((name?.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect()
}

pub(in crate::api) fn wire_text(value: &WireField) -> Option<String> {
    match value {
        WireField::Text(text) if text != "None" => Some(text.clone()),
        WireField::Text(_) | WireField::Missing(_) | WireField::Null => None,
    }
}
