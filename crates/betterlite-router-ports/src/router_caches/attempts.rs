use super::{callback_params, generic_attempts::provider_class, total_tokens};
use crate::completion_ports::routing::generic_failure_router;
use betterlite_core::api::passthrough_call::PassthroughCallError as Passthrough;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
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
use betterlite_router::router_predicates::params::ResolvedProvider;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use chrono::{DateTime, FixedOffset};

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

pub type DeploymentCallbacks = Callbacks<dyn CallTarget>;

pub struct Callbacks<T: ?Sized> {
    pub inner: Arc<T>,
    pub source: Arc<dyn RouterSource>,
    pub cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    pub clock: Arc<dyn WrapperClock>,
    pub leg: AttemptLeg,
}

pub(super) struct Attempt {
    source: Arc<dyn RouterSource>,
    cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
    counters: Arc<RouterCounters<RoutingStateStore>>,
    clock: Arc<dyn WrapperClock>,
    leg: AttemptLeg,
    pub(super) call_type: String,
    pub(super) params: RequestMap,
    pub(super) provider: Option<ResolvedProvider>,
    start: DateTime<FixedOffset>,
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

impl Attempt {
    pub(super) fn stamped(mut self) -> Self {
        // Keep both channels for token credits and cost polls, but route by the group's internal stamp.
        if let Some(Json::Object(internal)) = self.params.get("litellm_metadata")
            && internal.contains_key("model_group")
        {
            let stamp = internal.clone();
            let metadata = self.params.entry("metadata".to_owned());
            let bucket = metadata.or_insert_with(|| Json::Object(RequestMap::new()));
            if let Json::Object(fields) = bucket {
                fields.extend(stamp);
            }
        }
        self
    }
}

impl<T: ?Sized> Callbacks<T> {
    pub(super) fn begin(&self, call_type: &str, request: &RequestMap) -> Attempt {
        let params = callback_params(request);
        Attempt {
            source: Arc::clone(&self.source),
            cooldowns: Arc::clone(&self.cooldowns),
            counters: Arc::clone(&self.counters),
            clock: Arc::clone(&self.clock),
            leg: self.leg,
            call_type: call_type.to_owned(),
            provider: self.response_provider(call_type, request),
            params,
            start: self.clock.now(),
        }
    }
}

impl DeploymentCallbacks {
    async fn observe(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        entry: Entry,
    ) -> Result<CallOutcome, CallError> {
        let attempt = self.begin(self.name(), &request);
        let result = match entry {
            Entry::Call => self.inner.call(request, logging).await,
            Entry::Retry => self.inner.retry(request, logging).await,
        };
        match &result {
            Ok(answer) => {
                let body = match answer {
                    CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => body,
                    CallOutcome::ChatStream(stream) => &stream.model_response,
                };
                attempt.success(total_tokens(body));
            }
            Err(error) => {
                attempt
                    .failure(&error.class, error.response_headers.as_deref())
                    .await;
            }
        }
        result
    }
}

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
            let lookup = router.catalog_queries(&catalog).lookup;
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
        let lookup = router.catalog_queries(&catalog).lookup;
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

impl Attempt {
    pub(super) async fn generic_failure(&self, error: &GenericError) {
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
        self.failure(&report.class, report.response_headers.as_deref())
            .await;
    }
}
