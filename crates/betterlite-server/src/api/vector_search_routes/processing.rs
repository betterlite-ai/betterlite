use betterlite_router_ports::proxy_router::router::ProxyRouter;
use rand::{Rng, SeedableRng as _, rngs::StdRng};
use std::collections::BTreeMap;
use std::sync::PoisonError;

use super::sdk::InvokeError;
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
use crate::routing::routing_timeouts;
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
use betterlite_models::passthrough_policies::sdk_timeout::{
    DeploymentTimeouts as SdkDeploymentTimeouts, RequestTimeouts,
    RouterTimeouts as SdkRouterTimeouts, TimeoutValue, resolve_sdk_timeout, timeout_value,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_router::routing_timeouts::plan::{
    RequestTimeouts as RouterRequest, select_timeouts,
};
use betterlite_router::routing_timeouts::seconds::Seconds;

mod fallback;
mod model;
use self::model::routing::{route_model, team_default};
use super::timeout_response;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_server_management::model_listing::access::KeyModelFields;
use serde_path_to_error::Segment;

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
    processed.data.remove("fallback_depth");
    if let Some(metadata) = caller_metadata { processed.data.insert("metadata".to_owned(), metadata); }
    let id = processed.logging.litellm_call_id.clone();
    let reply = FailureReply { state, key, id: &id };
    let Some(router) = state.catalog.as_deref() else { return internal_error(); };
    let Ok(caller) = KeyModelFields::from_key(key) else { return internal_error(); };
    if let Err(error) = team_default(router, &caller, &mut processed.data) {
        return error_response(&reply, request, &error, &BTreeMap::new());
    }
    let mut random = StdRng::from_rng(&mut *state.server.executor.random.lock().unwrap_or_else(PoisonError::into_inner));
    let mut call = Call { state, router, stores, key, caller, logging: &mut processed.logging };
    let result = if route_type == RouteType::VectorStoreSearch && processed.data.get("model").and_then(JsonValue::as_str).is_some_and(|model| !model.is_empty()) {
        Box::pin(fallback::search(&mut call, processed.data, &mut random)).await
    } else {
        Box::pin(call.execute(processed.data, route_type, &mut random)).await
    };
    match result {
        Ok(body) => success(state, key, &id, body),
        Err(Failure::Provider(error)) => error_response(&reply, request, &error, &BTreeMap::new()),
        Err(Failure::Lookup(error)) => error_response(&reply, request, &ProviderFailure::status(400, error.to_string()), &BTreeMap::new()),
        Err(Failure::Invalid(message)) => detail_response(400, &message),
        Err(Failure::Timeout) => timeout_response(),
        Err(Failure::Invoke(error)) => match *error {
            InvokeError::Sdk(source) => sdk_failure(state, key, request, &source, &id),
            InvokeError::Deadline(_) => timeout_response(),
            other @ (InvokeError::Policy(_) | InvokeError::Transport(_) | InvokeError::Worker(_) | InvokeError::Closed(_)) => { tracing::error!(%other, "vector store transport unavailable"); internal_error() }
        },
    }
}

enum Failure {
    Lookup(CatalogLookupError),
    Provider(ProviderFailure),
    Invalid(String),
    Timeout,
    Invoke(Box<InvokeError>),
}

struct Call<'request> {
    state: &'request Routes,
    stores: &'request Stores,
    router: &'request ProxyRouter,
    key: &'request UserAPIKeyAuth,
    caller: KeyModelFields,
    logging: &'request mut LoggingState,
}

impl Call<'_> {
    #[rustfmt::skip]
    async fn execute<R>(&mut self, mut data: Object, route: RouteType, random: &mut R) -> Result<Field, Failure> where R: Rng + Send {
        route_model(self, &mut data, route, random)?;
        match self.stores.credentials.fill_missing(&mut data) {
            Ok(Some(name)) => tracing::debug!(credential = %name, "the credential matched none"),
            Ok(None) => {}
            Err(error) => return Err(Failure::Invalid(error.to_string())),
        }
        let args = serde_path_to_error::deserialize(JsonValue::Object(data)).map_err(|error| {
            let Some(Segment::Map { key: field }) = error.path().iter().next() else {
                return Failure::Invalid("a vector store request field has an invalid type".to_owned());
            };
            Failure::Invalid(format!("the {field} field has an invalid type"))
        })?;
        let server = &self.state.server;
        let env = PrePostEnv {
            debug: DebugSettings::default(), globals: GlobalFlags::default(),
            decision: Decision { content: false, key_info: false },
            redactor: &server.executor.redactor, log: &TracingSink, input_callbacks: &[], sentry: None, logger_fn: None,
            now: server.virtual_key_auth.clock.now().fixed_offset(),
        };
        let mut log = LogContext { state: self.logging, env: &env };
        Box::pin(sdk::execute(server, self.stores, route, args, &mut log)).await.map_err(|error| Failure::Invoke(Box::new(error)))
    }
}

// metadata.user_api_key_* would let a caller replace the fields the proxy stamps from its own key
#[rustfmt::skip]
fn sanitized_metadata(metadata: JsonValue) -> JsonValue {
    let JsonValue::Object(mut fields) = metadata else { return metadata; };
    fields.retain(|name, _value| !name.starts_with("user_api_key_"));
    JsonValue::Object(fields)
}

// _update_kwargs_with_deployment: the request, deployment and router levels, then litellm_settings and pass_through_request_timeout
#[rustfmt::skip]
fn resolve_timeout(server: &ServerState, data: &mut Object, index: usize, route: RouteType) -> Result<(), ProviderFailure> {
    let section = &server.config.sections.routing_timeouts;
    let seconds = if route == RouteType::VectorStoreCreate {
        let settings = routing_timeouts::resolve(section).map_err(|error| ProviderFailure::status(400, error.to_string()))?;
        let params = settings.deployments.get(index).ok_or_else(|| ProviderFailure::deployment(None))?;
        let request = RouterRequest {
            stream: false, stream_timeout: None,
            timeout: data.get("timeout").and_then(JsonValue::as_f64).map(Seconds),
            request_timeout: data.get("request_timeout").and_then(JsonValue::as_f64).map(Seconds),
        };
        select_timeouts(&request, params, &settings.router).attempt.0
    } else {
        search_timeout(server, data, index)?
    };
    data.insert("timeout".to_owned(), JsonValue::from(seconds));
    data.remove("request_timeout");
    Ok(())
}

#[rustfmt::skip]
fn search_timeout(server: &ServerState, data: &Object, index: usize) -> Result<f64, ProviderFailure> {
    let sections = &server.config.sections;
    let section = &sections.routing_timeouts;
    let global = section.global;
    let configured = global.explicitly_set.then_some(global.seconds);
    let request = RequestTimeouts {
        stream: false, stream_timeout: None,
        timeout: timeout_value(data.get("timeout")),
        request_timeout: timeout_value(data.get("request_timeout")),
    };
    let selected = section.deployments.get(index).copied().unwrap_or_default();
    let deployment = SdkDeploymentTimeouts {
        stream_timeout: selected.stream_timeout.map(TimeoutValue::Number),
        timeout: selected.timeout.map(TimeoutValue::Number),
        request_timeout: selected.request_timeout.map(TimeoutValue::Number),
    };
    let router = SdkRouterTimeouts {
        stream_timeout: None, timeout: configured.or(section.router.timeout).map(TimeoutValue::Number),
    };
    let settings_timeout = sections.passthrough_request_policies.request_timeout;
    resolve_sdk_timeout(&request, &deployment, &router, configured, settings_timeout)
        .map_err(|error| ProviderFailure::status(400, error.to_string()))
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
    // A provider status outside 400-599 would answer success, so use the proxy's 500.
    let status = if (400..=599).contains(&failure.status) { failure.status } else { 500 };
    let error_type = wire_text(&failure.error_type).unwrap_or_else(|| openai_error_type_for(status).to_owned());
    let exception = ProxyException::new(ProxyExceptionInit {
        message: failure.message.clone(), error_type, param: wire_text(&failure.param),
        code: ExceptionCode::Status(i64::from(status)), headers, openai_code: wire_text(&failure.code),
        provider_specific_fields: BTreeMap::new(),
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
fn wire_text(value: &WireField) -> Option<String> {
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
