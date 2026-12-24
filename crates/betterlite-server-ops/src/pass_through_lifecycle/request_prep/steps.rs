use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::owned_parameter_names::owned_names;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::DecodedJson;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_guardrail_policy::GuardrailMetadata;
use betterlite_core::api::request_principal_metadata::{Metadata, PrincipalFacts};
use betterlite_guardrails::passthrough_policy::collect_guardrails;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_logging::otel::plumbing::context::parent_span::span_context_from_value;
use betterlite_models::decisions::Json;
use betterlite_models::passthrough_policies::generic_timeout::resolve_passthrough_timeout;
use betterlite_openai::openai_base_config::Object as JsonMap;
use opentelemetry::trace::SpanContext;
use url::Url;

use super::errors::{BodyFailure, LoggingFailure, PassThroughError, UpstreamFailure};
use super::prepare::PassThroughDeps;
use super::types::{IncomingRequest, PassThroughArgs};
use betterlite_server_base::request_body::decode_request_body;
use betterlite_server_passthrough::pass_through_logging::log_payload::PassthroughLogPayload;
use betterlite_server_passthrough::passthrough::request_context::{
    PassThroughContextError, PassThroughKey,
};

const PARENT_OTEL_SPAN_KEY: &str = "parent_otel_span";
const GUARDRAILS_KEY: &str = "guardrails";
const METADATA_KEY: &str = "metadata";
const MODEL_KEY: &str = "model";
const STREAM_KEY: &str = "stream";
const UNKNOWN_MODEL: &str = "unknown";

pub(super) fn key_record(
    auth: &UserAPIKeyAuth,
) -> Result<(PassThroughKey, Option<SpanContext>), PassThroughError> {
    let encoded = serde_json::to_value(auth).map_err(key_metadata_error)?;
    let principal: PrincipalFacts =
        serde_json::from_value(encoded.clone()).map_err(key_metadata_error)?;
    let parent = encoded.get(PARENT_OTEL_SPAN_KEY).cloned();
    let parent_span = parent.as_ref().and_then(|value| {
        let model = serde_json::from_value::<OtelModelValue>(value.clone()).ok()?;
        span_context_from_value(&model)
    });
    let parent_json = match parent {
        Some(value) => serde_json::from_value::<Json>(value).map_err(key_metadata_error)?,
        None => Json::Null,
    };
    let key = PassThroughKey {
        principal,
        parent_otel_span: parent_json,
        model_max_budget: None,
        team_model_max_budget: None,
        user_model_max_budget: None,
        end_user_model_max_budget: None,
    };
    Ok((key, parent_span))
}

const fn key_metadata_error(source: serde_json::Error) -> PassThroughError {
    PassThroughError::Logging {
        source: LoggingFailure::Context {
            source: PassThroughContextError::KeyMetadata { source },
        },
    }
}

pub(super) fn initial_body(
    args: &PassThroughArgs,
    req: &IncomingRequest,
    is_multipart: bool,
) -> Result<JsonMap, PassThroughError> {
    if let Some(custom) = args.custom_body.as_ref().filter(|body| !body.is_empty()) {
        return Ok(custom.clone());
    }
    if is_multipart {
        return Ok(JsonMap::new());
    }
    match decode_request_body(&req.body.bytes, &ApiLimits::default()) {
        Ok(DecodedJson::Parsed { body, .. }) => Ok(body.into_iter().collect()),
        Ok(DecodedJson::Unreadable(_error)) => Ok(JsonMap::new()),
        Err(source) => Err(PassThroughError::Body {
            source: BodyFailure::Decode { source },
        }),
    }
}

pub(super) fn apply_guardrails(
    body: &mut JsonMap,
    key: &PassThroughKey,
    args: &PassThroughArgs,
) -> Result<Vec<String>, PassThroughError> {
    let key_metadata = guardrail_metadata(Some(&key.principal.metadata));
    let team_metadata = guardrail_metadata(key.principal.team_metadata.as_ref());
    let Some(configured) = collect_guardrails(
        &key_metadata,
        &team_metadata,
        args.guardrails_config.as_ref(),
    ) else {
        return Ok(Vec::new());
    };
    if configured.is_empty() {
        return Ok(Vec::new());
    }
    let mut names: Vec<String> = configured.into_keys().collect();
    names.sort();
    let metadata = metadata_object(body)?;
    let mut entries = JsonMap::new();
    for name in &names {
        entries.insert(name.clone(), JsonValue::Bool(true));
    }
    metadata.insert(GUARDRAILS_KEY.to_owned(), JsonValue::Object(entries));
    Ok(names)
}

fn guardrail_metadata(metadata: Option<&Metadata>) -> GuardrailMetadata {
    metadata.map_or_else(GuardrailMetadata::default, |fields| GuardrailMetadata {
        guardrails: guardrail_names(fields),
        policies: Vec::new(),
    })
}

fn guardrail_names(metadata: &Metadata) -> Vec<String> {
    match metadata.get(GUARDRAILS_KEY) {
        Some(Json::List(items)) => items.iter().filter_map(listed_name).collect(),
        Some(_) | None => Vec::new(),
    }
}

fn listed_name(value: &Json) -> Option<String> {
    match value {
        Json::Text(name) => Some(name.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn metadata_object(body: &mut JsonMap) -> Result<&mut JsonMap, PassThroughError> {
    let value = body
        .entry(METADATA_KEY.to_owned())
        .or_insert(JsonValue::Null);
    if value.is_null() {
        *value = JsonValue::Object(JsonMap::new());
    }
    if let JsonValue::Object(map) = value {
        return Ok(map);
    }
    Err(PassThroughError::Body {
        source: BodyFailure::MetadataNotObject,
    })
}

pub(super) fn passthrough_model(body: &JsonMap) -> String {
    match body.get(MODEL_KEY) {
        Some(JsonValue::String(model)) if !model.is_empty() => model.clone(),
        Some(_) | None => UNKNOWN_MODEL.to_owned(),
    }
}

pub(super) fn to_request_data(body: &JsonMap) -> Result<RequestData, PassThroughError> {
    let mut data = RequestData::new();
    for (name, value) in body {
        let entry: Json =
            serde_json::from_value(value.clone()).map_err(|source| PassThroughError::Logging {
                source: LoggingFailure::Encode { source },
            })?;
        data.insert(name.clone(), entry);
    }
    Ok(data)
}

pub(super) fn strip_litellm_keys(body: &mut JsonMap) {
    for name in owned_names() {
        body.remove(&name);
    }
}

pub(super) fn logging_payload(
    args: &PassThroughArgs,
    req: &IncomingRequest,
    url: &Url,
    body: &JsonMap,
) -> Result<PassthroughLogPayload, PassThroughError> {
    let request_body = serde_json::to_value(body).map_err(|source| PassThroughError::Logging {
        source: LoggingFailure::Encode { source },
    })?;
    Ok(PassthroughLogPayload {
        url: url.as_str().to_owned(),
        request_method: Some(req.method.as_str().to_owned()),
        request_body: Some(request_body),
        response_body: None,
        cost_per_request: args.cost_per_request,
    })
}

pub(super) fn resolve_stream_flag(
    body: &JsonMap,
    route_stream: Option<bool>,
) -> Result<Option<bool>, PassThroughError> {
    match body.get(STREAM_KEY) {
        None => Ok(route_stream),
        Some(JsonValue::Bool(flag)) => Ok(Some(*flag)),
        Some(JsonValue::Null) => Ok(Some(false)),
        Some(_) => Err(PassThroughError::Body {
            source: BodyFailure::StreamNotBoolean,
        }),
    }
}

pub(super) fn upstream_client(
    deps: &PassThroughDeps,
    args: &PassThroughArgs,
) -> Result<(Duration, ProxiedClient), PassThroughError> {
    let seconds = resolve_passthrough_timeout(args.timeout, deps.config.request_timeout);
    let timeout =
        Duration::try_from_secs_f64(seconds).map_err(|source| PassThroughError::Upstream {
            source: UpstreamFailure::Timeout { seconds, source },
        })?;
    let client = deps
        .client_pool
        .client(timeout)
        .map_err(|source| PassThroughError::Upstream {
            source: UpstreamFailure::Pool { source },
        })?;
    Ok((timeout, client))
}
