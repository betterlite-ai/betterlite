use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::usage::{ReasoningTokenCounter, calculate_usage};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::passthrough_call::PassthroughCallError as Passthrough;
use betterlite_core::api::responses_stream_primitives::decode::JsonShape;
use betterlite_core::api::responses_stream_primitives::error_fields::{
    StreamErrorAttributes, StreamErrorObject, error_status_and_message,
};
use betterlite_core::api::responses_stream_primitives::failure::map_stream_error_to_exception;
use betterlite_core::stream_log_assembly::responses::logging_usage;
use betterlite_error::error::ErrorClass;
use betterlite_logging::fields::usage::{ResponseUsage, get_usage_from_response_obj};
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::router_predicates::params::{ParamSupport as _, ResolvedProvider};
use betterlite_router::routing_state::metadata::COUNTED_TOKENS_KEY;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;

use super::{Attempt, Callbacks, generic_attempts::provider_class};
use crate::completion_ports::routing::generic_failure_router;
use crate::proxy_router::pre_call_inputs::RouterParams;
use crate::router_source::RouterSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptLeg {
    Async,
    Sync,
}

pub type DeploymentCallbacks = Callbacks<dyn CallTarget>;
type TargetResponse = Result<CallOutcome, CallError>;

#[async_trait]
impl CallTarget for DeploymentCallbacks {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn call(&self, request: RequestMap, logging: Option<&LoggingHandle>) -> TargetResponse {
        let attempt = Attempt::begin(self, self.name(), &request);
        observe(attempt, self.inner.call(request, logging)).await
    }

    async fn retry(&self, request: RequestMap, logging: Option<&LoggingHandle>) -> TargetResponse {
        let attempt = Attempt::begin(self, self.name(), &request);
        observe(attempt, self.inner.retry(request, logging)).await
    }
}

impl<T: ?Sized> Callbacks<T> {
    pub(super) fn stamped(&self, name: &str, request: &RequestMap) -> Attempt {
        let mut call = Attempt::begin(self, name, request);
        // Keep both channels for token credits and cost polls, but route by the group's internal stamp.
        let Some(Json::Object(internal)) = call.params.get("litellm_metadata") else {
            return call;
        };
        if internal.contains_key("model_group") {
            let stamp = internal.clone();
            let entry = call.params.entry("metadata".to_owned());
            let bucket = entry.or_insert_with(|| Json::Object(RequestMap::new()));
            if let Json::Object(fields) = bucket {
                fields.extend(stamp);
            }
        }
        call
    }

    #[must_use]
    pub fn observe_passthrough(&self, params: &RequestMap, result: SuccessResult) -> SuccessResult {
        if matches!(result, SuccessResult::Other(Json::Null)) {
            return result;
        }
        let attempt = self.stamped(ALLM_PASSTHROUGH_ROUTE, params);
        attempt.success(total_tokens(result.response()));
        result
    }
}

async fn observe<F>(call: Attempt, pending: F) -> TargetResponse
where
    F: Future<Output = TargetResponse> + Send,
{
    let result = pending.await;
    match &result {
        Ok(CallOutcome::Response(body) | CallOutcome::ResponsesStream(body)) => {
            call.success(total_tokens(body));
        }
        Ok(CallOutcome::ChatStream(stream)) => {
            call.success(total_tokens(&stream.model_response));
        }
        Err(error) => {
            call.failure(&error.class, error.response_headers.as_deref())
                .await;
        }
    }
    result
}

pub(super) async fn generic_failure(call: &Attempt, error: &GenericError) {
    let GenericError::Failed(failure) = error else {
        return;
    };
    if matches!(
        failure.cause,
        FailureCause::Argument { .. } | FailureCause::Hop { .. }
    ) {
        return;
    }
    let mut report = generic_failure_router(failure);
    // A raw HTTPStatusError has a response but no exception status_code for cooldown.
    if let FailureCause::Passthrough(cause) = &failure.cause {
        let status = match cause {
            Passthrough::Routing { status, .. } => Some(*status),
            Passthrough::Mapped(provider) => Some(provider.status_code),
            Passthrough::Resolution(_) | Passthrough::MantleEndpoint(_) => Some(400),
            Passthrough::UpstreamStatus { .. }
            | Passthrough::ProviderNotFound(_)
            | Passthrough::Transport(_) => None,
        };
        if let Some(code) = status {
            report.class = provider_class(Some(code), &cause.to_string());
        }
    }
    call.failure(&report.class, report.response_headers.as_deref())
        .await;
}

pub(super) fn total_tokens(body: &Json) -> i64 {
    if object_field(body, "kind").and_then(JsonShape::optional_str) == Some("chunks")
        && let Some(Json::List(chunks)) = object_field(body, "chunks")
    {
        // TextAnswer::Chunks holds serialized chunks and the last usage is cumulative.
        for chunk in chunks.iter().rev() {
            if let Json::Text(text) = chunk
                && text.len() <= ApiLimits::default().max_json_bytes
                && let Ok(decoded) = serde_json::from_str::<Json>(text)
                && let Some(fields) = usage_fields(&decoded)
            {
                return usage_tokens(Some(fields));
            }
        }
        return 0;
    }
    // RagCompletion collects all chunks. Each usage report is cumulative, including the last one.
    let fields = if let Json::List(chunks) = body {
        chunks.iter().rev().find_map(usage_fields)
    } else {
        usage_fields(body)
    };
    usage_tokens(fields)
}

pub(super) fn usage_tokens(fields: Option<&RequestMap>) -> i64 {
    let usage = fields.map_or(ResponseUsage::Absent, |mapping| {
        ResponseUsage::Mapping(mapping.clone())
    });
    match get_usage_from_response_obj(usage, None, &logging_usage) {
        Ok(counts) => counts.total_tokens,
        Err(error) => {
            tracing::debug!(%error, "the deployment answer carried invalid usage");
            0
        }
    }
}

pub(super) fn usage_fields(body: &Json) -> Option<&RequestMap> {
    let response = object_field(body, "response").unwrap_or(body);
    let Some(Json::Object(fields)) = object_field(response, "usage") else {
        return None;
    };
    Some(fields)
}

// Messages supply token counts directly and have no reasoning text to tokenize here.
pub(super) struct ReportedUsage;
impl ReasoningTokenCounter for ReportedUsage {
    type Failure = Infallible;
    fn count_reasoning_tokens(&self, _text: &str) -> Result<usize, Infallible> {
        Ok(0)
    }
}

pub(super) fn message_tokens(fields: RequestMap) -> i64 {
    if !fields.contains_key("input_tokens") && !fields.contains_key("iterations") {
        return usage_tokens(Some(&fields));
    }
    match calculate_usage(&Json::Object(fields), None, None, None, &ReportedUsage) {
        Ok(usage) => usage.total_tokens,
        Err(error) => {
            tracing::debug!(%error, "invalid Messages usage");
            0
        }
    }
}

const METADATA_FIELDS: &[&str] = &[
    "model_group",
    "deployment",
    "internal_call_origin",
    COUNTED_TOKENS_KEY,
];

pub(super) fn callback_params(request: &RequestMap) -> RequestMap {
    let mut params = RequestMap::new();
    for key in ["model_info", "metadata", "litellm_metadata"] {
        let Some(Json::Object(fields)) = request.get(key) else {
            continue;
        };
        let names: &[&str] = if key == "model_info" {
            &["id"]
        } else {
            METADATA_FIELDS
        };
        let mut facts = RequestMap::new();
        for &name in names {
            let Some(value) = fields.get(name) else {
                continue;
            };
            let kept = match value {
                Json::Text(text) if text.len() <= ApiLimits::default().max_json_bytes => {
                    value.clone()
                }
                Json::Number(count) if count.as_i64().is_some() => value.clone(),
                Json::Null
                | Json::Text(_)
                | Json::Bool(_)
                | Json::Number(_)
                | Json::List(_)
                | Json::Object(_) => Json::Null,
            };
            facts.insert(name.to_owned(), kept);
        }
        params.insert(key.to_owned(), Json::Object(facts));
    }
    for key in ["timeout", "client_side_timeout"] {
        if let Some(value @ (Json::Bool(_) | Json::Number(_))) = request.get(key) {
            params.insert(key.to_owned(), value.clone());
        }
    }
    params
}

pub(super) fn response_terminal(event: &Json, attempt: &Attempt) -> Result<bool, ErrorClass> {
    let payload = match object_field(event, "type").and_then(JsonShape::optional_str) {
        Some("response.completed" | "response.incomplete") => return Ok(true),
        Some("response.failed") => object_field(event, "response").unwrap_or(event),
        Some("error") => event,
        _ => return Ok(false),
    };
    let error = object_field(payload, "error").unwrap_or(payload);
    let object = if let Json::Object(fields) = error {
        StreamErrorObject::Mapping(fields)
    } else {
        StreamErrorObject::Attributes(StreamErrorAttributes::default())
    };
    if let Some(target) = &attempt.provider
        && let Ok(redactor) = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
    {
        return Err(map_stream_error_to_exception(
            object,
            &target.model,
            &target.custom_llm_provider,
            &redactor,
        ));
    }
    let (status, message) = error_status_and_message(object);
    Err(provider_class(Some(status), &message))
}

pub(super) fn response_provider(
    source: &Arc<dyn RouterSource>,
    name: &str,
    request: &RequestMap,
) -> Option<ResolvedProvider> {
    if !matches!(name, "responses" | "aresponses") {
        return None;
    }
    let model = request.get("model")?.optional_str()?;
    let provider = request
        .get("custom_llm_provider")
        .and_then(JsonShape::optional_str);
    RouterParams {
        source: Arc::clone(source),
    }
    .resolve_provider(model, provider)
}
