use std::collections::{BTreeMap, BTreeSet};
use std::ptr;

use axum::Json;
use axum::http::header::HeaderValue;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_search_execution::error::SearchError;
use betterlite_core::api::vector_store_http_create_read::error::CreateReadError;
use betterlite_core::api::vector_store_http_write::error::WriteError;
use betterlite_core::api::vector_store_search::error::{
    SdkFailure, SdkRaise, VectorStoreSearchError as SdkError, failure,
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
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::passthrough_policies::sdk_timeout::{
    DeploymentTimeouts as SdkDeploymentTimeouts, RequestTimeouts,
    RouterTimeouts as SdkRouterTimeouts, TimeoutValue, resolve_sdk_timeout, timeout_value,
};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::fields::text as catalog_text;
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
use crate::routing::simple_shuffle::pick_matching;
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
    let id = processed.logging.litellm_call_id.clone();
    let reply = FailureReply { state, key, id: &id };
    let routed = match route_model(&state.server, state.catalog.as_deref(), key, &mut processed.data) {
        Ok(index) => index,
        Err(failure) => return error_response(&reply, request, &failure, &BTreeMap::new()),
    };
    if let Some(index) = routed
        && let Err(failure) = resolve_timeout(&state.server, &mut processed.data, index, route_type)
    {
        return error_response(&reply, request, &failure, &BTreeMap::new());
    }
    match stores.credentials.fill_missing(&mut processed.data) {
        Ok(Some(name)) => tracing::debug!(credential = %name, "the credential matched none"),
        Ok(None) => {}
        Err(error) => return detail_response(400, &error.to_string()),
    }
    if let Some((field, _value)) = validate_argument_fields(&processed.data) {
        return detail_response(400, &format!("the {field} field has an invalid type"));
    }
    let args = match serde_json::from_value(JsonValue::Object(processed.data)) {
        Ok(fields) => fields,
        Err(_error) => return detail_response(400, "a vector store request field has an invalid type"),
    };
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

// _ageneric_api_call_with_fallbacks: a model group or a deployment's own model selects its parameters, credential and provider
#[rustfmt::skip]
fn route_model(server: &ServerState, catalog: Option<&ProxyRouter>, key: &UserAPIKeyAuth, data: &mut Object) -> Result<Option<usize>, ProviderFailure> {
    let model = match data.get("model") {
        Some(JsonValue::String(model)) => model.clone(),
        Some(JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_)) | None => return Ok(None),
    };
    if model.is_empty() { return Ok(None); }
    let unknown = || ProviderFailure::deployment(Some(model.as_str()));
    let catalog = catalog.ok_or_else(unknown)?;
    let snapshot = catalog.catalog_snapshot();
    let queries = catalog.catalog_queries(&snapshot);
    let admin = user_api_key_has_admin_view(key);
    let team_id = if admin { None } else { key.view.token.team_id.as_deref().filter(|team| !team.is_empty()) };
    let mapped = server.config.sections.pre_call.model_alias_map.get(&model).map(String::as_str).unwrap_or(&model);
    let mut rows = if let Some(row) = queries.lookup.get_deployment(mapped).map_err(|_error| unknown())? {
        vec![row.clone()]
    } else {
        queries.lookup.get_model_list(Some(mapped), team_id).map_err(|_error| unknown())?
    };
    if rows.is_empty() {
        rows.extend(snapshot.models.iter().filter(|row| litellm_model(row) == mapped).cloned());
    }
    rows.extend(snapshot.models.iter().filter(|row| catalog_text(&row.model_info, "team_public_model_name") == Some(mapped)).cloned());
    rows.retain(|row| eligible_deployment(row, mapped, team_id, admin));
    let mut seen = BTreeSet::new();
    let matching: Vec<&ChatDeployment> = rows.iter().filter_map(|row| {
        let id = row.id()?;
        if !seen.insert(id.to_owned()) { return None; }
        let position = snapshot.models.iter().position(|entry| entry.id() == Some(id))?;
        server.executor.deployments.get(position)
    }).collect();
    let deployment = pick_matching(&server.executor, &model, &matching, "a model group or deployment model").map_err(|_error| unknown())?;
    let Some(index) = server.executor.deployments.iter().position(|candidate| ptr::addr_eq(candidate, deployment)) else { return Err(unknown()); };
    let Some(configured) = server.config.model_list.get(index) else { return Err(unknown()); };
    data.insert("model".to_owned(), JsonValue::String(deployment.litellm_model.clone()));
    if let Some(mock) = server.config.sections.mock_response.deployments.get(index).and_then(Option::as_ref) {
        let value = serde_json::to_value(mock).map_err(|_error| ProviderFailure::status(500, "the configured mock response could not be encoded".to_owned()))?;
        data.insert("mock_response".to_owned(), value);
    }
    let params = &configured.litellm_params;
    if let Some(key) = params.api_key.as_ref().filter(|key| !key.expose_secret().is_empty()) {
        data.entry("api_key".to_owned()).or_insert_with(|| JsonValue::String(key.expose_secret().to_owned()));
    }
    if let Some(base) = params.api_base.as_ref().filter(|base| !base.is_empty()) {
        data.entry("api_base".to_owned()).or_insert_with(|| JsonValue::String(base.clone()));
    }
    if let Some(name) = server.config.sections.model_info_v1.deployments.get(index).and_then(|entry| entry.litellm_credential_name.clone()) {
        data.entry("litellm_credential_name".to_owned()).or_insert_with(|| JsonValue::String(name));
    }
    let declared = server.config.sections.provider_resolution.deployments.get(index).and_then(Option::as_deref).filter(|name| !name.is_empty());
    let names = BTreeSet::new();
    let context = ResolutionContext {
        catalog: &server.shared.bundled_catalog, known_model_names: &names, custom_providers: &names,
        environment: &server.shared.environment, registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(), globals: GlobalCredentials::from(&server.config),
    };
    let request = ResolutionRequest { model: &deployment.litellm_model, custom_llm_provider: declared, api_base: None, api_key: None };
    // provider_for_generic_call: the declaration, then the model's own prefix or get_llm_provider's inference
    let request_provider = data.get("custom_llm_provider").and_then(JsonValue::as_str).map(str::to_owned);
    let deployment_prefix = deployment.litellm_model.split_once('/').and_then(|(prefix, _)| prefix.parse::<ProviderId>().ok().map(|provider| provider.to_string()));
    let provider = request_provider
        .or_else(|| declared.map(str::to_owned))
        .or(deployment_prefix)
        .or_else(|| resolve(&request, &context).ok().map(|resolved| resolved.provider.slug().to_owned()));
    if let Some(name) = provider {
        data.entry("custom_llm_provider".to_owned()).or_insert(JsonValue::String(name));
    }
    Ok(Some(index))
}

fn eligible_deployment(
    row: &DeploymentSpec,
    requested: &str,
    team_id: Option<&str>,
    admin: bool,
) -> bool {
    if admin {
        return true;
    }
    match (team_id, catalog_text(&row.model_info, "team_id")) {
        (Some(team), Some(owner)) => {
            owner == team
                && (row.model_name == requested
                    || catalog_text(&row.model_info, "team_public_model_name") == Some(requested)
                    || litellm_model(row) == requested
                    || row.id() == Some(requested))
        }
        (Some(_), None) | (None, None) => {
            row.model_name == requested
                || litellm_model(row) == requested
                || row.id() == Some(requested)
        }
        (None, Some(_)) => false,
    }
}

fn validate_argument_fields(data: &Object) -> Option<(&'static str, &JsonValue)> {
    let fields: [(&str, fn(&JsonValue) -> bool); 5] = [
        ("query", |value: &JsonValue| {
            matches!(
                value,
                JsonValue::String(_) | JsonValue::Array(_) | JsonValue::Null
            )
        }),
        ("vector_store_id", |value: &JsonValue| {
            matches!(value, JsonValue::String(_) | JsonValue::Null)
        }),
        ("custom_llm_provider", |value: &JsonValue| {
            matches!(value, JsonValue::String(_) | JsonValue::Null)
        }),
        ("timeout", |value: &JsonValue| {
            value.as_f64().is_some() || value.is_null()
        }),
        ("request_timeout", |value: &JsonValue| {
            value.as_f64().is_some() || value.is_null()
        }),
    ];
    for (field, valid) in fields {
        if let Some(value) = data.get(field).filter(|value| !valid(value)) {
            return Some((field, value));
        }
    }
    if let Some(JsonValue::Object(headers)) = data.get("extra_headers") {
        if headers.values().any(|value| !value.is_string()) {
            return data
                .get("extra_headers")
                .map(|value| ("extra_headers", value));
        }
    } else if let Some(value) = data.get("extra_headers").filter(|value| !value.is_null()) {
        return Some(("extra_headers", value));
    }
    None
}

// _update_kwargs_with_deployment: the request, deployment and router levels, then litellm_settings and pass_through_request_timeout
#[rustfmt::skip]
fn resolve_timeout(server: &ServerState, data: &mut Object, index: usize, route: RouteType) -> Result<(), ProviderFailure> {
    let section = &server.config.sections.routing_timeouts;
    let configured = section.global.explicitly_set.then_some(section.global.seconds);
    let request = RequestTimeouts {
        stream: false, stream_timeout: None,
        timeout: timeout_value(data.get("timeout")), request_timeout: timeout_value(data.get("request_timeout")),
    };
    let selected = section.deployments.get(index).copied().unwrap_or_default();
    let deployment = SdkDeploymentTimeouts {
        stream_timeout: selected.stream_timeout.map(TimeoutValue::Number), timeout: selected.timeout.map(TimeoutValue::Number),
        request_timeout: selected.request_timeout.map(TimeoutValue::Number),
    };
    let router = SdkRouterTimeouts { stream_timeout: None, timeout: configured.or(section.router.timeout).map(TimeoutValue::Number) };
    let settings_timeout = if route == RouteType::VectorStoreCreate { None } else { server.config.sections.passthrough_request_policies.request_timeout };
    let seconds = resolve_sdk_timeout(&request, &deployment, &router, configured, settings_timeout)
        .map_err(|error| ProviderFailure::status(400, error.to_string()))?;
    data.insert("timeout".to_owned(), JsonValue::from(seconds));
    data.remove("request_timeout");
    Ok(())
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
    error_response(&FailureReply { state, key, id }, request, &raised, &provider_headers(error))
}

struct FailureReply<'reply> {
    state: &'reply Routes,
    key: &'reply UserAPIKeyAuth,
    id: &'reply str,
}

// _handle_llm_api_exception: the response's own headers as a projection, Retry-After kept bare, then the proxy's headers
#[rustfmt::skip]
fn error_response(reply: &FailureReply<'_>, request: &Parts, failure: &ProviderFailure, provider_headers: &BTreeMap<String, String>) -> Response {
    let mut headers = allowed_response_headers(&BTreeMap::new(), provider_headers);
    if let Some((_name, value)) = provider_headers.iter().find(|(name, _value)| name.eq_ignore_ascii_case("retry-after")) {
        headers.insert("retry-after".to_owned(), value.clone());
    }
    headers.extend(error_headers(reply.state, reply.key, reply.id));
    let exception = provider_exception(failure, headers);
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
fn wire_text(value: &WireField) -> Option<String> {
    match value {
        WireField::Text(text) if text != "None" => Some(text.clone()),
        WireField::Text(_) | WireField::Missing(_) | WireField::Null => None,
    }
}

#[rustfmt::skip]
fn provider_exception(failure: &ProviderFailure, headers: BTreeMap<String, String>) -> ProxyException {
    // _handle_llm_api_exception: a status outside 400-599 would answer success, so it becomes the proxy's 500
    let status = if (400..=599).contains(&failure.status) { failure.status } else { 500 };
    let error_type = wire_text(&failure.error_type).unwrap_or_else(|| openai_error_type_for(status).to_owned());
    ProxyException::new(ProxyExceptionInit {
        message: failure.message.clone(),
        error_type,
        param: wire_text(&failure.param),
        code: ExceptionCode::Status(i64::from(status)),
        headers,
        openai_code: wire_text(&failure.code),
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
    let mut output = BTreeMap::new();
    for (name, value) in headers {
        if let Field::Text(text) = value { output.insert(name.clone(), text.clone()); }
    }
    output
}
