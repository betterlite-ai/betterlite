use std::collections::BTreeMap;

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
    SdkFailure, SdkRaise, VectorStoreSearchError as SdkError, failure,
};
use betterlite_core::api::vector_store_search::provider::resolve_provider;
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
use betterlite_openai::chat::deployment::Provider;
use betterlite_openai::openai_base_config::Object;
use secrecy::ExposeSecret as _;

use super::{Routes, Stores, sdk};
use crate::api::fine_tuning_reply::success_headers;
use crate::api::responses_read_routes::error::pre_call_failure;
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::ProxyFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall as _, PreCallInput};
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;

#[rustfmt::skip]
pub(super) async fn run(state: &Routes, stores: &Stores, key: &UserAPIKeyAuth, request: &Parts, (route_type, data): (RouteType, Object)) -> Response {
    let caller_metadata = data.get("metadata").cloned().map(sanitized_metadata);
    let input = PreCallInput { data, request, key, route_type, version: state.version.as_deref(), model: None, skip_guardrails: false };
    let mut processed = match state.step.pre_call(input).await {
        Ok(admitted) => admitted,
        Err(error) => return pre_call_failure(error),
    };
    // Processing adds proxy-only metadata that must stay out of an upstream store.
    processed.data.remove("metadata");
    if let Some(metadata) = caller_metadata { processed.data.insert("metadata".to_owned(), metadata); }
    let mut args = match serde_json::from_value(JsonValue::Object(processed.data)) {
        Ok(fields) => fields,
        Err(error) => return detail_response(400, &error.to_string()),
    };
    let id = processed.logging.litellm_call_id.clone();
    if let Err(failure) = route_model(&state.server, &mut args) {
        return error_response(&FailureReply { state, key, id: &id }, request, &failure, BTreeMap::new());
    }
    match args.load_credentials(stores.credentials.as_ref()) {
        Ok(Some(warning)) => tracing::debug!(credential = %warning.credential_name, "the credential matched none"),
        Ok(None) => {}
        Err(error) => return detail_response(400, &error.to_string()),
    }
    let task = invoke(&state.server, stores, route_type, args, &mut processed.logging);
    match Box::pin(task).await {
        Ok(body) => success(state, key, &id, body),
        Err(error) => sdk_failure(state, key, request, &error, &id),
    }
}

// metadata.user_api_key_* would let a caller replace the fields the proxy stamps from its own key
#[rustfmt::skip]
fn sanitized_metadata(metadata: JsonValue) -> JsonValue {
    let JsonValue::Object(mut fields) = metadata else { return metadata; };
    fields.retain(|name, _value| !name.starts_with("user_api_key_"));
    JsonValue::Object(fields)
}

// The router's generic-call path: a named model selects its deployment's model, credentials and provider; an unknown one is the router's 400
#[rustfmt::skip]
fn route_model(server: &ServerState, args: &mut sdk::Arguments) -> Result<(), ProviderFailure> {
    let model = match args.params.get("model") {
        Some(Field::Text(model)) if !model.is_empty() => model.clone(),
        Some(Field::Text(_) | Field::Null | Field::Bool(_) | Field::Number(_) | Field::List(_) | Field::Object(_)) | None => return Ok(()),
    };
    let deployment = pick_deployment(&server.executor, &model).map_err(|_error| ProviderFailure::deployment(Some(model.as_str())))?;
    args.params.insert("model".to_owned(), Field::Text(deployment.litellm_model.clone()));
    if let Some(key) = &deployment.api_key {
        args.params.entry("api_key".to_owned()).or_insert_with(|| Field::Text(key.expose_secret().to_owned()));
    }
    if !deployment.api_base.is_empty() {
        args.params.entry("api_base".to_owned()).or_insert_with(|| Field::Text(deployment.api_base.clone()));
    }
    let provider = provider_name(&deployment.litellm_model).or_else(|| match deployment.provider {
        Provider::OpenAi { .. } => Some(String::from("openai")),
        Provider::Unsupported { .. } => None,
    });
    if let Some(provider) = provider { args.custom_llm_provider = Some(provider); }
    Ok(())
}

// provider_for_generic_call's second rule: a model carrying a known provider prefix keeps it
fn provider_name(model: &str) -> Option<String> {
    if !model.contains('/') {
        return None;
    }
    resolve_provider("search", Some(model))
        .ok()
        .map(|resolved| resolved.provider.to_string())
}

#[rustfmt::skip]
fn success(state: &Routes, key: &UserAPIKeyAuth, id: &str, body: Field) -> Response {
    let version = state.version.as_deref();
    let timing = state.server.config.sections.detailed_timing;
    let Ok(mut headers) = success_headers(version.unwrap_or_default(), timing, key, &Object::new()) else { return internal_error(); };
    if let Ok(value) = HeaderValue::from_str(id) { headers.insert("x-litellm-call-id", value); }
    (headers, Json(body)).into_response()
}

#[rustfmt::skip]
async fn invoke(server: &ServerState, stores: &Stores, route: RouteType, args: sdk::Arguments, logging: &mut LoggingState) -> Result<Field, SdkError> {
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision { content: false, key_info: false },
        redactor: &server.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: super::registry::epoch_seconds((server.executor.clock)()).fixed_offset(),
    };
    let mut log = LogContext { state: logging, env: &env };
    sdk::execute(server, stores, route, args, &mut log).await
}

#[rustfmt::skip]
fn sdk_failure(state: &Routes, key: &UserAPIKeyAuth, request: &Parts, error: &SdkError, id: &str) -> Response {
    let redactor = &state.server.executor.redactor;
    let raised = match failure(error, redactor) {
        SdkRaise::Exception(raised) => {
            let SdkFailure { status, kind, param, code, message, .. } = raised;
            ProviderFailure { message: redactor.redact_string(&message), status, error_type: kind, param, code }
        }
        SdkRaise::TypeError(raised) => ProviderFailure::status(400, redactor.redact_string(&raised.message)),
    };
    error_response(&FailureReply { state, key, id }, request, &raised, provider_headers(error))
}

struct FailureReply<'a> {
    state: &'a Routes,
    key: &'a UserAPIKeyAuth,
    id: &'a str,
}

// _handle_llm_api_exception: the exception's own headers first, then the proxy's, both filtered as unsafe ones are
#[rustfmt::skip]
fn error_response(reply: &FailureReply<'_>, request: &Parts, failure: &ProviderFailure, provider_headers: BTreeMap<String, String>) -> Response {
    let mut headers = allowed_response_headers(&provider_headers, &BTreeMap::new());
    headers.extend(error_headers(reply.state, reply.key, reply.id));
    let exception = provider_exception(failure, headers);
    proxy_exception_response(reply.state.error_request(request), ProxyFailure::Exception(&exception))
}

// get_custom_headers for a failed call: cost 0, the proxy version, the call id and the key's limits, with no timing
#[rustfmt::skip]
fn error_headers(state: &Routes, key: &UserAPIKeyAuth, id: &str) -> BTreeMap<String, String> {
    let view = KeyHeaderView::from_key(key).unwrap_or_default();
    let input = CustomHeadersInput {
        model_region: view.allowed_model_region.clone(),
        key: view,
        call_id: Some(id.to_owned()),
        version: state.version.clone(),
        response_cost: Some(JsonValue::from(0_i64)),
        read_timing_from_logging: false,
        ..Default::default()
    };
    custom_headers(&input, state.server.config.sections.detailed_timing)
        .into_iter()
        .filter_map(|(name, value)| Some((name?.as_str().to_owned(), value.to_str().ok()?.to_owned())))
        .collect()
}

#[rustfmt::skip]
fn provider_exception(failure: &ProviderFailure, headers: BTreeMap<String, String>) -> ProxyException {
    let error_type = match &failure.error_type {
        WireField::Text(text) if text != "None" => text.clone(),
        WireField::Text(_) | WireField::Missing(_) | WireField::Null => openai_error_type_for(failure.status).to_owned(),
    };
    let param = match &failure.param {
        WireField::Text(text) if text != "None" => Some(text.clone()),
        WireField::Text(_) | WireField::Missing(_) | WireField::Null => None,
    };
    let openai_code = match &failure.code {
        WireField::Text(text) if text != "None" => Some(text.clone()),
        WireField::Text(_) | WireField::Missing(_) | WireField::Null => None,
    };
    ProxyException::new(ProxyExceptionInit {
        message: failure.message.clone(),
        error_type,
        param,
        code: ExceptionCode::Status(i64::from(failure.status)),
        headers,
        openai_code,
        provider_specific_fields: BTreeMap::new(),
    })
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
    headers
        .iter()
        .filter_map(|(name, value)| match value {
            Field::Text(text) => Some((name.clone(), text.clone())),
            Field::Null | Field::Bool(_) | Field::Number(_) | Field::List(_) | Field::Object(_) => None,
        })
        .collect()
}
