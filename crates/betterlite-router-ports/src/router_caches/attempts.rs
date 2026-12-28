use std::convert::Infallible;

use betterlite_anthropic::usage::{ReasoningTokenCounter, calculate_usage};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::passthrough_call::PassthroughCallError as Passthrough;
use betterlite_core::api::responses_stream_primitives::decode::JsonShape;
use betterlite_core::api::responses_stream_primitives::error_fields::{
    StreamErrorAttributes, StreamErrorObject, error_status_and_message,
};
use betterlite_core::api::responses_stream_primitives::failure::{
    map_stream_error_to_exception, mid_stream_fallback_eligible,
};
use betterlite_core::stream_log_assembly::responses::logging_usage;
use betterlite_error::error::{
    ErrorClass, class_message,
    details::{MidStreamFallbackDetails, MidStreamStatus},
};
use betterlite_logging::fields::usage::{ResponseUsage, get_usage_from_response_obj};
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::cooldown_policy::failed_call::{FailedCall, retry_after_delay};
use betterlite_router::cooldown_policy::service::{CooldownAttempt, CooldownSource};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_observations::RouterObservations;
use betterlite_router::router_observations::failure::on_async_failure;
use betterlite_router::router_observations::logged::{
    counted_tokens, deployment_usage, failure_event, request_facts,
};
use betterlite_router::router_observations::success::{
    ObservationMetadata, SuccessEvent, on_success,
};
use betterlite_router::router_observations::usage::DeploymentUsage;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};

use super::{Attempt, Callbacks, generic_attempts::provider_class};
use crate::completion_ports::{error_classes::context, routing::generic_failure_router};
use crate::proxy_router::deployment_info::deployment_model_info;
use crate::proxy_router::router::ProxyRouter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptLeg {
    Async,
    Sync,
}

pub type DeploymentCallbacks = Callbacks<dyn CallTarget>;

impl Attempt {
    pub(super) async fn failure(&self, class: &ErrorClass, headers: Option<&ResponseHeaders>) {
        let end = self.clock.now();
        let Ok(router) = self.source.current() else {
            return;
        };
        let Some(mut failed) = FailedCall::from_attempt(&self.params, class, self.start, end)
        else {
            return;
        };
        if let Some(held) = headers {
            failed.header_retry_after = Some(retry_after_delay(
                held.get("retry-after"),
                end.timestamp_millis(),
            ));
        }
        self.cool(&router, &failed).await;
        if self.leg == AttemptLeg::Async {
            let observations = RouterObservations {
                counters: self.counters.as_ref(),
            };
            let event = failure_event(&self.call_type, request_facts(&self.params));
            if let Err(source) = on_async_failure(&observations, &event, end.to_utc()) {
                tracing::error!(%source, "failed to record the deployment request count");
            }
        }
    }

    async fn cool(&self, router: &ProxyRouter, failed: &FailedCall) {
        let attempt = CooldownAttempt {
            deployment_id: &failed.deployment_id,
            failure: &failed.failure,
            exception: &failed.exception,
            header_retry_after: failed.header_retry_after,
            requested_model_group: failed.requested_model_group.as_deref(),
        };
        // The retry must see the write, but the catalog lookup cannot cross the await.
        let pending = {
            let catalog = router.catalog_snapshot();
            let indexes = router.indexes_snapshot();
            let lookup = router.catalog_queries(&catalog, &indexes).lookup;
            self.cooldowns
                .cool_deployment(&lookup, CooldownSource::Callback(&attempt))
        };
        if let Err(error) = Box::pin(pending).await {
            tracing::error!(%error, "failed to apply the deployment cooldown");
        }
    }

    pub(super) fn success(&self, tokens: i64) {
        let now = self.clock.now().to_utc();
        let Ok(router) = self.source.current() else {
            return;
        };
        let request = request_facts(&self.params);
        let (Some(id), Some(group)) = (request.deployment_id, request.model_group) else {
            return;
        };
        if self.leg == AttemptLeg::Sync {
            self.sync_success(id);
            return;
        }
        let catalog = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let lookup = router.catalog_queries(&catalog, &indexes).lookup;
        let deployment = match lookup.get_deployment(id) {
            Ok(Some(found)) => usage_limits(&router, found, group),
            Ok(None) => return,
            Err(error) => {
                tracing::debug!(%error, "could not read the successful deployment");
                return;
            }
        };
        let event = SuccessEvent {
            call_type: Some(&self.call_type),
            total_tokens: Some(tokens),
            request,
            deployment: Some(&deployment),
        };
        let metadata = ObservationMetadata {
            counted_tokens: counted_tokens(&self.params),
        };
        let observations = RouterObservations {
            counters: self.counters.as_ref(),
        };
        let _key = on_success(&observations, &event, &metadata, now);
    }

    fn sync_success(&self, id: &str) {
        let name = self.call_type.as_str();
        if matches!(name, "retrieve_batch" | "aretrieve_batch") {
            return;
        }
        if let Err(error) = self.counters.increment_successes_for_minute(id) {
            tracing::debug!(%error, "failed to count the successful deployment attempt");
        }
    }
}

fn usage_limits(router: &ProxyRouter, found: &DeploymentSpec, group: &str) -> DeploymentUsage {
    match deployment_model_info(router, found, group) {
        Ok(Some(info)) => deployment_usage(found, &info),
        Ok(None) => deployment_usage(found, &found.model_info),
        Err(error) => {
            // The minute success still counts when model info cannot supply the usage limits.
            tracing::debug!(%error, "could not read the successful deployment's model info");
            DeploymentUsage::default()
        }
    }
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

pub(super) fn response_terminal(event: &Json, attempt: &Attempt) -> Result<bool, ErrorClass> {
    let kind = object_field(event, "type").and_then(JsonShape::optional_str);
    let payload = match kind {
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
    let class = if let Some(target) = &attempt.provider
        && let Ok(redactor) = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
    {
        map_stream_error_to_exception(
            object,
            &target.model,
            &target.custom_llm_provider,
            &redactor,
        )
    } else {
        let (status, message) = error_status_and_message(object);
        provider_class(Some(status), &message)
    };
    let facts = class.metadata();
    let status = facts.status_code;
    if kind == Some("error") && mid_stream_fallback_eligible(&class, Some(status)) {
        let message = class_message(&class);
        return Err(ErrorClass::MidStreamFallback(Box::new(
            MidStreamFallbackDetails {
                context: context(message, facts.model.as_deref(), facts.provider.as_deref()),
                original_status: MidStreamStatus(status),
                generated_content: String::new(),
                is_pre_first_chunk: false,
            },
        )));
    }
    Err(class)
}
