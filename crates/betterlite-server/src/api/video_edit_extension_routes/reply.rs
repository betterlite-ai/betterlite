use super::Call;
use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::response_tail::{finish_body, header_cost, header_input};
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::{
    custom_headers,
    input::{KeyHeaderView, LoggingHeaderView},
};
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::failure_hook::{hook::FailureKey, ports::RequestStatus};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::rewrites::resolve_call_id;
use crate::proxy_logging::state::{
    FailureCall,
    route_hooks::{post_call_failure_hook, update_request_status},
};
use axum::{
    Json,
    http::{HeaderName, HeaderValue},
    response::{IntoResponse as _, Response},
};
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_openai::openai_base_config::Object;
use std::collections::BTreeMap;
// ast-grep-ignore: no-long-names - ProxyLogging fixes this name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as callback_headers;

pub(super) fn exception(status: u16, message: String) -> ProxyException {
    let error_type = openai_error_type_for(status).to_owned();
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type,
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(super) fn dispatch_error(error: DispatchError) -> ProxyException {
    let DispatchError::Rejected {
        status,
        error_type,
        param,
        code,
        message,
    } = error
    else {
        return exception(500, error.to_string());
    };
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type,
        param,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: Some(code),
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(super) async fn hook_failure(call: &Call<'_>, error: ProxyHookError, data: Object) -> Response {
    let failure = match error {
        ProxyHookError::Proxy(proxy) => *proxy,
        ProxyHookError::Http { status, detail }
        | ProxyHookError::GuardrailRaised {
            status,
            message: detail,
            ..
        } => exception(status, detail),
        ProxyHookError::ModifyResponse(_)
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_) => exception(500, "video processing failed".to_owned()),
    };
    handle_exception(call, failure, data).await
}

pub(super) async fn handle_exception(
    call: &Call<'_>,
    mut failure: ProxyException,
    mut data: Object,
) -> Response {
    let server = &call.routes.server;
    let path = call.parts.uri.path();
    let error = ProxyHookError::from(failure.clone());
    let event = FailureCall {
        request_data: &mut data,
        error: &error,
        auth: call.key,
        key: FailureKey {
            request_route: Some(path.to_owned()),
            team_id: team_id(call.key).map(str::to_owned),
            logged_key_metadata: Object::new(),
        },
        error_type: None,
        route: Some(path),
        traceback: None,
        logging: None,
    };
    if let Some(replacement) = post_call_failure_hook(&server.shared.proxy_logging, event).await {
        failure = exception(replacement.status, replacement.detail);
    }
    failure_headers(call, failure, &data).await
}

async fn failure_headers(call: &Call<'_>, mut failure: ProxyException, data: &Object) -> Response {
    let server = &call.routes.server;
    let id = data
        .get("litellm_call_id")
        .and_then(JsonValue::as_str)
        .map_or_else(
            || {
                resolve_call_id(
                    call.parts
                        .headers
                        .get("x-litellm-call-id")
                        .and_then(|value| value.to_str().ok()),
                )
            },
            str::to_owned,
        );
    let key = KeyHeaderView::from_key(call.key).unwrap_or_default();
    let mut input = header_input(
        key,
        Some(&id),
        &Object::new(),
        data,
        Some(JsonValue::from(0_i64)),
    );
    input.read_timing_from_logging = false;
    input.version = Some(env!("CARGO_PKG_VERSION").to_owned());
    let headers = custom_headers(&input, server.config.sections.detailed_timing);
    failure.headers.extend(lowercased_headers(&headers));
    failure
        .headers
        .extend(extras(call, data, &JsonValue::Null).await);
    failure
        .headers
        .retain(|name, _| !is_unsafe_header_name(name));
    render(call, &failure)
}

fn render(call: &Call<'_>, failure: &ProxyException) -> Response {
    let server = &call.routes.server;
    let request = ErrorRequest {
        method: &call.parts.method,
        path: call.parts.uri.path(),
        headers: &call.parts.headers,
        span: None,
        span_logger: None,
        otel_v2: false,
        notices: server.proxy_diagnostics.notices.as_ref(),
        include_call_id_in_error_body: server
            .config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
    };
    proxy_exception_response(request, ProxyFailure::Exception(failure))
}

async fn extras(call: &Call<'_>, data: &Object, value: &JsonValue) -> BTreeMap<String, String> {
    let headers = lowercased_headers(&call.parts.headers);
    callback_headers(
        &call.routes.server.shared.proxy_logging,
        data,
        call.key,
        value,
        Some(&headers),
    )
    .await
}

pub(super) async fn success(
    call: &Call<'_>,
    data: &Object,
    mut body: JsonValue,
    id: &str,
    (log, request, client_model): (LoggingHeaderView, Object, Option<&str>),
) -> Response {
    let server = &call.routes.server;
    let hidden = body
        .get("_hidden_params")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();
    let key = KeyHeaderView::from_key(call.key).unwrap_or_default();
    let mut input = header_input(key, Some(id), &hidden, &request, header_cost(&hidden, data));
    input.version = Some(env!("CARGO_PKG_VERSION").to_owned());
    input.logging = Some(log);
    let mut headers = custom_headers(&input, server.config.sections.detailed_timing);
    for (name, value) in extras(call, data, &body).await {
        if !is_unsafe_header_name(&name)
            && let Ok(field) = HeaderName::try_from(name)
            && let Ok(text) = HeaderValue::from_str(&value)
        {
            headers.insert(field, text);
        }
    }
    if let Some(fields) = body.as_object_mut() {
        override_model(fields, &hidden, data, client_model);
        finish_body(fields, data);
    }
    update_request_status(&server.shared.proxy_logging, id, RequestStatus::Success).await;
    (headers, Json(body)).into_response()
}
