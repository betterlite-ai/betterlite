use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::stream_log_assembly::responses::logging_usage;
use betterlite_logging::fields::usage::{ResponseUsage, get_usage_from_response_obj};
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_policy::failed_call::{FailedCall, retry_after_delay};
use betterlite_router::cooldown_policy::service::{
    CooldownAttempt, CooldownPolicyService, CooldownSource,
};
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
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use chrono::{DateTime, Utc};

use crate::proxy_router::deployment_info::deployment_model_info;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptLeg {
    Async,
    Sync,
}

enum Entry {
    Call,
    Retry,
}

pub struct DeploymentCallbacks {
    pub inner: Arc<dyn CallTarget>,
    pub source: Arc<dyn RouterSource>,
    pub cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    pub clock: Arc<dyn WrapperClock>,
    pub leg: AttemptLeg,
}

#[async_trait]
impl CallTarget for DeploymentCallbacks {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.observe(request, logging, Entry::Call).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.observe(request, logging, Entry::Retry).await
    }
}

// The target owns the request, but the callbacks need no copy of the prompt or provider credentials.
fn attempt_params(request: &RequestMap) -> RequestMap {
    [
        "model_info",
        "metadata",
        "litellm_metadata",
        "client_side_timeout",
        "timeout",
    ]
    .into_iter()
    .filter_map(|key| {
        request
            .get(key)
            .map(|value| (key.to_owned(), value.clone()))
    })
    .collect()
}

impl DeploymentCallbacks {
    async fn observe(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        entry: Entry,
    ) -> Result<CallOutcome, CallError> {
        let params = attempt_params(&request);
        let start = self.clock.now();
        let result = match entry {
            Entry::Call => self.inner.call(request, logging).await,
            Entry::Retry => self.inner.retry(request, logging).await,
        };
        let end = self.clock.now();
        if let Ok(router) = self.source.current() {
            match &result {
                Ok(answer) => self.success(&router, &params, answer, end.to_utc()),
                Err(error) => {
                    let times = CallTimes { start, end };
                    self.failure(&router, &params, error, times).await;
                }
            }
        }
        result
    }

    async fn failure(
        &self,
        router: &ProxyRouter,
        params: &RequestMap,
        error: &CallError,
        times: CallTimes,
    ) {
        let Some(mut failed) =
            FailedCall::from_attempt(params, &error.class, times.start, times.end)
        else {
            return;
        };
        if let Some(headers) = &error.response_headers {
            failed.header_retry_after = Some(retry_after_delay(
                headers.get("retry-after"),
                times.end.timestamp_millis(),
            ));
        }
        self.cool(router, &failed).await;
        if self.leg == AttemptLeg::Async {
            let observations = RouterObservations {
                counters: self.counters.as_ref(),
            };
            let event = failure_event(self.name(), request_facts(params));
            if let Err(source) = on_async_failure(&observations, &event, times.end.to_utc()) {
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

    fn success(
        &self,
        router: &ProxyRouter,
        params: &RequestMap,
        answer: &CallOutcome,
        now: DateTime<Utc>,
    ) {
        let request = request_facts(params);
        let (Some(id), Some(group)) = (request.deployment_id, request.model_group) else {
            return;
        };
        if self.leg == AttemptLeg::Sync {
            if matches!(self.name(), "retrieve_batch" | "aretrieve_batch") {
                return;
            }
            if let Err(error) = self.counters.increment_successes_for_minute(id) {
                tracing::debug!(%error, "failed to count the successful deployment attempt");
            }
            return;
        }
        let catalog = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let lookup = router.catalog_queries(&catalog, &indexes).lookup;
        let deployment = match lookup.get_deployment(id) {
            Ok(Some(found)) => usage_limits(router, found, group),
            Ok(None) => return,
            Err(error) => {
                tracing::debug!(%error, "could not read the successful deployment");
                return;
            }
        };
        let event = SuccessEvent {
            call_type: Some(self.name()),
            total_tokens: Some(total_tokens(answer)),
            request,
            deployment: Some(&deployment),
        };
        let metadata = ObservationMetadata {
            counted_tokens: counted_tokens(params),
        };
        let observations = RouterObservations {
            counters: self.counters.as_ref(),
        };
        let _key = on_success(&observations, &event, &metadata, now);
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

fn total_tokens(answer: &CallOutcome) -> i64 {
    let body = match answer {
        CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => body,
        CallOutcome::ChatStream(stream) => &stream.model_response,
    };
    // RagCompletion collects all chunks. Each usage report is cumulative, including the last one.
    let fields = if let Json::List(chunks) = body {
        chunks.iter().rev().find_map(usage_fields)
    } else {
        usage_fields(body)
    };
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

fn usage_fields(body: &Json) -> Option<&RequestMap> {
    let response = object_field(body, "response").unwrap_or(body);
    let Some(Json::Object(fields)) = object_field(response, "usage") else {
        return None;
    };
    Some(fields)
}
