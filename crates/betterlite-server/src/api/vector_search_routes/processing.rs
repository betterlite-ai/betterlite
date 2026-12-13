use std::collections::BTreeMap;

use super::sdk::{Arguments, InvokeError};
use super::{Routes, Stores, sdk, timeout_response};
use crate::api::fine_tuning_reply::success_headers;
use crate::api::response_tail::finish_body;
use crate::api::responses_read_routes::error::pre_call_failure;
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::ProxyFailure;
use crate::messages_call::steps::mock_params_disallowed;
use crate::messages_call::{MessagesCallError, merge_overrides};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall as _, PreCallInput};
use crate::sse_error_frames::{ErrorFields, exception_detail_parts};
use crate::state::ServerState;
use axum::Json;
use axum::http::header::HeaderValue;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_search_execution::error::SearchError;
use betterlite_core::api::vector_store_http_create_read::error::CreateReadError;
use betterlite_core::api::vector_store_http_write::error::WriteError;
use betterlite_core::api::vector_store_search::error::{
    SdkRaise, VectorStoreSearchError as SdkError, failure,
};
use betterlite_error::envelope::{WireField, allowed_response_headers};
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json as Field;
use betterlite_openai::openai_base_config::Object;
use serde_path_to_error::Segment;

pub(super) async fn run(
    state: &Routes,
    stores: &Stores,
    key: &UserAPIKeyAuth,
    request: &Parts,
    (route_type, data): (RouteType, Object),
) -> Response {
    let caller_metadata = data.get("metadata").cloned().map(sanitized_metadata);
    let input = PreCallInput {
        data,
        request,
        key,
        route_type,
        version: state.version.as_deref(),
        model: None,
        skip_guardrails: false,
    };
    let mut processed = match state.step.pre_call(input).await {
        Ok(admitted) => admitted,
        Err(error) => return pre_call_failure(error),
    };
    let reply = FailureReply {
        state,
        key,
        id: &processed.logging.litellm_call_id,
    };
    let args = match arguments(&reply, request, stores, processed.data, caller_metadata) {
        Ok(args) => args,
        Err(response) => return *response,
    };
    // B8636 supplies router calls later. A body model is an SDK parameter here.
    let logging = &mut processed.logging;
    let result = Box::pin(invoke(&state.server, stores, route_type, args, logging)).await;
    let id = &logging.litellm_call_id;
    match result {
        Ok(body) => success(state, key, id, body),
        Err(error) => sdk_failure(state, key, request, &error, id),
    }
}

fn arguments(
    reply: &FailureReply<'_>,
    request: &Parts,
    stores: &Stores,
    mut data: Object,
    caller_metadata: Option<JsonValue>,
) -> Result<Arguments, Box<Response>> {
    let settings = &reply.state.server.config.sections;
    if let Err(error) = mock_params_disallowed(&data, settings.mock_testing_params.allowed) {
        let failure = MessagesCallError::Steps(error);
        let (message, fields) = exception_detail_parts(&failure.http_detail().unwrap_or_default());
        return Err(Box::new(error_response(
            reply,
            request,
            &ProviderFailure::status(failure.status(), message),
            &BTreeMap::new(),
            fields.unwrap_or_default(),
        )));
    }
    data.remove("enable_tag_filtering");
    if ["api_key", "api_base", "user_config"]
        .into_iter()
        .all(|name| !data.contains_key(name))
    {
        merge_overrides(&mut data);
    }
    // Processing adds proxy-only metadata that must stay out of an upstream store.
    data.remove("metadata");
    if let Some(metadata) = caller_metadata {
        data.insert("metadata".to_owned(), metadata);
    }
    match stores.credentials.fill_missing(&mut data) {
        Ok(Some(name)) => tracing::debug!(credential = %name, "the credential matched none"),
        Ok(None) => {}
        Err(error) => return Err(Box::new(detail_response(400, &error.to_string()))),
    }
    serde_path_to_error::deserialize(JsonValue::Object(data)).map_err(|error| {
        let detail = if let Some(Segment::Map { key }) = error.path().iter().next() {
            format!("the {key} field has an invalid type")
        } else {
            "a vector store request field has an invalid type".to_owned()
        };
        Box::new(detail_response(400, &detail))
    })
}

async fn invoke(
    server: &ServerState,
    stores: &Stores,
    route: RouteType,
    args: Arguments,
    logging: &mut LoggingState,
) -> Result<Field, InvokeError> {
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &server.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: server.virtual_key_auth.clock.now().fixed_offset(),
    };
    let mut log = LogContext {
        state: logging,
        env: &env,
    };
    Box::pin(sdk::execute(server, stores, route, args, &mut log)).await
}

// metadata.user_api_key_* would let a caller replace the fields the proxy stamps from its own key
fn sanitized_metadata(metadata: JsonValue) -> JsonValue {
    let JsonValue::Object(mut fields) = metadata else {
        return metadata;
    };
    fields.retain(|name, _value| !name.starts_with("user_api_key_"));
    JsonValue::Object(fields)
}

fn success(state: &Routes, key: &UserAPIKeyAuth, id: &str, body: Field) -> Response {
    let version = state.version.as_deref();
    let timing = state.server.config.sections.detailed_timing;
    let Ok(mut headers) = success_headers(version.unwrap_or_default(), timing, key, &Object::new())
    else {
        return internal_error();
    };
    if let Ok(value) = HeaderValue::from_str(id) {
        headers.insert("x-litellm-call-id", value);
    }
    let Ok(mut response) = serde_json::to_value(body) else {
        return internal_error();
    };
    if let JsonValue::Object(fields) = &mut response {
        finish_body(fields, &Object::new());
    }
    (headers, Json(response)).into_response()
}

fn sdk_failure(
    state: &Routes,
    key: &UserAPIKeyAuth,
    request: &Parts,
    cause: &InvokeError,
    id: &str,
) -> Response {
    let error = match cause {
        InvokeError::Sdk(source) => source,
        InvokeError::Deadline(_) => return timeout_response(),
        InvokeError::Policy(_)
        | InvokeError::Transport(_)
        | InvokeError::Worker(_)
        | InvokeError::Closed(_) => {
            tracing::error!(%cause, "vector store transport unavailable");
            return internal_error();
        }
    };
    let redactor = &state.server.executor.redactor;
    let provider = match failure(error, redactor) {
        SdkRaise::Exception(raised) => ProviderFailure {
            message: redactor.redact_string(&raised.message),
            status: raised.status,
            error_type: raised.kind,
            param: raised.param,
            code: raised.code,
        },
        SdkRaise::TypeError(raised) => {
            ProviderFailure::status(400, redactor.redact_string(&raised.message))
        }
    };
    error_response(
        &FailureReply { state, key, id },
        request,
        &provider,
        &provider_headers(error),
        ErrorFields::new(),
    )
}

struct FailureReply<'reply> {
    state: &'reply Routes,
    key: &'reply UserAPIKeyAuth,
    id: &'reply str,
}

// _handle_llm_api_exception: the response's own headers as a projection, Retry-After kept bare, then the proxy's headers
#[rustfmt::skip]
fn error_response(
    reply: &FailureReply<'_>,
    request: &Parts,
    failure: &ProviderFailure,
    provider_headers: &BTreeMap<String, String>,
    provider_specific_fields: ErrorFields,
) -> Response {
    let mut headers = allowed_response_headers(&BTreeMap::new(), provider_headers);
    if let Some((_name, value)) = provider_headers.iter().find(|(name, _value)| name.eq_ignore_ascii_case("retry-after")) {
        headers.insert("retry-after".to_owned(), value.clone());
    }
    headers.extend(error_headers(reply.state, reply.key, reply.id));
    // A provider status outside 400-599 would answer success, so use the proxy's 500.
    let status = if (400..=599).contains(&failure.status) { failure.status } else { 500 };
    let error_type = wire_text(&failure.error_type).unwrap_or_else(|| openai_error_type_for(status).to_owned());
    let exception = ProxyException::new(ProxyExceptionInit {
        message: failure.message.clone(), error_type, param: wire_text(&failure.param),
        code: ExceptionCode::Status(i64::from(status)), headers, openai_code: wire_text(&failure.code),
        provider_specific_fields,
    });
    proxy_exception_response(reply.state.error_request(request), ProxyFailure::Exception(&exception))
}

// get_custom_headers for a failed call: cost 0, the proxy version, the call id and the key's limits, with no timing
#[rustfmt::skip]
fn error_headers(state: &Routes, key: &UserAPIKeyAuth, id: &str) -> BTreeMap<String, String> {
    let view = KeyHeaderView::from_key(key).unwrap_or_default();
    let input = CustomHeadersInput {
        model_region: view.allowed_model_region.clone(), key: view, call_id: Some(id.to_owned()),
        version: state.version.clone(), response_cost: Some(JsonValue::from(0_i64)),
        model_id: None, cache_key: None, api_base: None, hidden_params: Object::new(),
        fastest_batch: None, request_data: Object::new(), timeout: None, logging: None,
        read_timing_from_logging: false, extra: Vec::new(),
    };
    custom_headers(&input, state.server.config.sections.detailed_timing)
        .into_iter()
        .filter_map(|(name, value)| Some((name?.as_str().to_owned(), value.to_str().ok()?.to_owned())))
        .collect()
}

#[rustfmt::skip]
pub(super) fn wire_text(value: &WireField) -> Option<String> {
    match value {
        WireField::Text(text) if text != "None" => Some(text.clone()),
        WireField::Text(_) | WireField::Missing(_) | WireField::Null => None,
    }
}

#[rustfmt::skip]
fn provider_headers(error: &SdkError) -> BTreeMap<String, String> {
    let headers = match error {
        SdkError::Search { source: SearchError::Provider(exception), .. }
        | SdkError::Create { source: CreateReadError::Write(WriteError::Provider(exception)), .. } => &exception.headers,
        SdkError::Unsupported { .. } | SdkError::InvalidProvider { .. } | SdkError::UnresolvedProvider { .. }
        | SdkError::InvalidEmbeddingExecutor | SdkError::Field { .. } | SdkError::Logging(_) | SdkError::Timeout(_)
        | SdkError::Encode(_) | SdkError::Search { .. } | SdkError::Create { .. } => return BTreeMap::new(),
    };
    headers.iter().filter_map(|(name, value)| {
        let Field::Text(text) = value else { return None; };
        Some((name.clone(), text.clone()))
    }).collect()
}
