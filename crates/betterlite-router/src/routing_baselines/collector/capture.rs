use std::sync::atomic::Ordering;

use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_prediction_targets::plan_counting::ThinkingCacheSupport;
use betterlite_anthropic::cache_prediction_targets::target::{
    NativePredictionTarget, resolve_baseline_target, supported_baseline_recipient,
};
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_core::routes::CallType;
use betterlite_models::baseline_history::model::{BaselineObservation, Outcome};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::ResolutionContext;

use crate::deployment_identity::spec::DeploymentSpec;

use super::{
    BaselineContext, BaselineLog, BaselineRouter, CapturedObservation, Clock, Collector,
    CompletionEvent, MAX_SESSION_LENGTH, PreCallRequest, PredictionTarget, RouteStamp,
    SCOPE_PREFIX, TokenCounter,
};
use crate::routing_baselines::digest::canonical_sha256;

fn session<'request>(request: &PreCallRequest<'request>) -> Option<&'request str> {
    let found = [
        request.session_id,
        request.metadata_session,
        request.call_session_id,
    ]
    .into_iter()
    .flatten()
    .find(|candidate| !candidate.is_empty())?;
    (found.chars().count() <= MAX_SESSION_LENGTH).then_some(found)
}

fn eligible<'request>(
    request: &PreCallRequest<'request>,
) -> Option<(&'request RouteStamp, &'request str)> {
    let route = request.route?;
    let session_id = session(request)?;
    (!request.caller_hash.is_empty()).then_some((route, session_id))
}

fn uncertain(
    capture: &CapturedObservation,
    available_at: f64,
    reason: &str,
) -> CapturedObservation {
    let mut updated = capture.clone();
    updated.observation.available_at = available_at;
    updated.observation.reason = Some(reason.to_owned());
    updated
}

fn response_cache_capture(context: &BaselineContext) -> CapturedObservation {
    let mut result = context.capture.clone();
    result.observation.outcome = Outcome::ResponseCache;
    result.observation.reason = Some("response_cache_hit".to_owned());
    result
}

fn scope_digest(
    request: &PreCallRequest<'_>,
    route: &RouteStamp,
    session_id: &str,
    params: &JsonObject,
    prices: Option<&JsonObject>,
) -> String {
    let scope_value = vec![
        Json::Text(request.caller_hash.to_owned()),
        Json::Text(session_id.to_owned()),
        Json::Text(route.router_name.clone()),
        Json::Text(route.baseline_deployment_id.clone()),
        Json::Object(params.clone()),
        prices.cloned().map_or(Json::Null, Json::Object),
    ];
    format!(
        "{SCOPE_PREFIX}{}",
        canonical_sha256(&Json::List(scope_value))
    )
}

fn model_for(target: &PredictionTarget, baseline_model: &str) -> String {
    match target {
        PredictionTarget::Native(native) => native.model.clone(),
        PredictionTarget::Unsupported(_) => baseline_model.to_owned(),
    }
}

fn initial_observation(request: &PreCallRequest<'_>) -> BaselineObservation {
    BaselineObservation {
        request_id: request.request_id.to_owned(),
        started_at: request.started_at,
        available_at: request.started_at,
        outcome: Outcome::Uncertain,
        baseline_equivalent: false,
        usage: None,
        plan: None,
        minimum_cache_tokens: 0,
        reason: Some("incomplete_response".to_owned()),
    }
}

enum CheckedTarget<'target> {
    Native(&'target NativePredictionTarget),
    Rejected(&'static str),
}

fn prediction_target(
    deployment: &DeploymentSpec,
    anthropic: &AnthropicSettings,
    resolution: &ResolutionContext<'_>,
) -> PredictionTarget {
    match resolve_baseline_target(&deployment.litellm_params, anthropic, resolution) {
        Ok(target) => PredictionTarget::Native(target),
        Err(reason) => PredictionTarget::Unsupported(reason),
    }
}

impl<C, R, T, S, M> Collector<C, R, T, S, M>
where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    async fn context(
        &self,
        request: &PreCallRequest<'_>,
        resolution: &ResolutionContext<'_>,
    ) -> Option<BaselineContext> {
        let (route, session_id) = eligible(request)?;
        let deployment = self.router.deployment(&route.baseline_deployment_id)?;
        let target = prediction_target(&deployment, &self.anthropic, resolution);
        let prices = self
            .router
            .prices(Some(&route.baseline_deployment_id), &route.baseline_model)
            .await;
        let capture = CapturedObservation {
            scope: scope_digest(
                request,
                route,
                session_id,
                &deployment.litellm_params,
                prices.as_ref(),
            ),
            api_key_hash: request.caller_hash.to_owned(),
            session_id: session_id.to_owned(),
            router_name: route.router_name.clone(),
            baseline_model: route.baseline_model.clone(),
            model: model_for(&target, &route.baseline_model),
            prices,
            observation: initial_observation(request),
        };
        let generation = self
            .generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        Some(BaselineContext {
            capture,
            target,
            baseline_deployment_id: route.baseline_deployment_id.clone(),
            invalidated: None,
            generation,
        })
    }

    // async_pre_call_deployment_hook: attach a pending capture, or retire a retried attempt.
    pub async fn pre_call(
        &self,
        log: &mut BaselineLog,
        request: &PreCallRequest<'_>,
        resolution: &ResolutionContext<'_>,
    ) {
        if request.call_type != CallType::AnthropicMessages || request.internal_call {
            return;
        }
        if log.context.is_some() {
            self.invalidate(log, "retried_request");
            return;
        }
        log.context = self.context(request, resolution).await;
    }

    // invalidate_baseline_cache: an attempt that can no longer be compared publishes an uncertain observation.
    pub fn invalidate(&self, log: &mut BaselineLog, reason: &str) {
        let Some(context) = &mut log.context else {
            return;
        };
        context.invalidated = Some(reason.to_owned());
        let available_at = context.capture.observation.started_at.max(self.clock.now());
        log.observation = Some(uncertain(&context.capture, available_at, reason));
    }

    // finalize_baseline_cache: publish the observation a finished request proves, or retire the attempt.
    pub async fn finalize(&self, log: &mut BaselineLog, event: &CompletionEvent<'_>) {
        let Some(context) = log.context.clone() else {
            return;
        };
        match self.capture(&context, event).await {
            Some(capture) => {
                let active = log
                    .context
                    .as_ref()
                    .is_some_and(|active| active.generation == context.generation);
                if active {
                    log.observation = Some(capture);
                }
            }
            None => self.invalidate(log, "observation_unavailable"),
        }
    }

    fn checked_target<'target>(
        &self,
        context: &'target BaselineContext,
        event: &CompletionEvent<'_>,
    ) -> CheckedTarget<'target> {
        match &context.target {
            PredictionTarget::Unsupported(reason) => CheckedTarget::Rejected(reason.reason()),
            PredictionTarget::Native(target) => {
                if supported_baseline_recipient(target, &event.wire, &self.anthropic) {
                    CheckedTarget::Native(target)
                } else {
                    CheckedTarget::Rejected("unsupported_baseline_recipient")
                }
            }
        }
    }

    async fn complete_capture(
        &self,
        context: &BaselineContext,
        event: &CompletionEvent<'_>,
        target: &NativePredictionTarget,
    ) -> Option<CapturedObservation> {
        let body: Json = serde_json::from_str(event.body).ok()?;
        let Json::Object(fields) = &body else {
            return None;
        };
        let same = event.router_model_id == Some(context.baseline_deployment_id.as_str())
            && matches!(
                fields.get("model"),
                Some(Json::Text(model)) if model.as_str() == target.model.as_str()
            );
        let (plan, reason) = self
            .plan(target, &event.wire, event.body, event.usage)
            .await;
        let minimum = self.minimum.minimum_tokens(&target.model);
        let original = &context.capture.observation;
        let mut updated = context.capture.clone();
        updated.observation = BaselineObservation {
            request_id: original.request_id.clone(),
            started_at: original.started_at,
            available_at: event.completion_start_time,
            outcome: Outcome::Complete,
            baseline_equivalent: same,
            usage: event.usage.cloned(),
            plan,
            minimum_cache_tokens: minimum,
            reason,
        };
        Some(updated)
    }

    async fn capture(
        &self,
        context: &BaselineContext,
        event: &CompletionEvent<'_>,
    ) -> Option<CapturedObservation> {
        let original = &context.capture.observation;
        if event.cache_hit.0 {
            return Some(response_cache_capture(context));
        }
        let started = original.started_at;
        let available = event.completion_start_time;
        let now = self.clock.now();
        let complete = event.provider == "anthropic"
            && event.status_code == 200
            && (!event.stream || event.prompt_cache_response_complete);
        let within_window = (started..=now).contains(&available);
        if context.invalidated.is_some() || !complete || !within_window {
            let reason = context
                .invalidated
                .as_deref()
                .unwrap_or("incomplete_response");
            return Some(uncertain(&context.capture, started.max(now), reason));
        }
        let target = match self.checked_target(context, event) {
            CheckedTarget::Native(target) => target,
            CheckedTarget::Rejected(reason) => {
                return Some(uncertain(&context.capture, available, reason));
            }
        };
        self.complete_capture(context, event, target).await
    }
}
