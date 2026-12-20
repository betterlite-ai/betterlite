use std::sync::atomic::Ordering;

use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_prediction_targets::counting::TokenCounter;
use betterlite_anthropic::cache_prediction_targets::plan_counting::ThinkingCacheSupport;
use betterlite_anthropic::cache_prediction_targets::target::{
    resolve_baseline_target, supported_baseline_recipient,
};
use betterlite_models::baseline_history::model::{BaselineObservation, Outcome};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionContext;

use super::{
    BaselineContext, BaselineLog, BaselineRouter, CapturedObservation, Clock, Collector,
    CompletionEvent, MAX_SESSION_LENGTH, PreCallRequest, PredictionTarget, SCOPE_PREFIX,
};
use crate::routing_baselines::digest::digest;

fn text_of(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(text)) => Some(text),
        _ => None,
    }
}

fn session<'request>(request: &PreCallRequest<'request>) -> Option<&'request str> {
    [
        request.session_id,
        request.metadata_session,
        request.call_session_id,
    ]
    .into_iter()
    .flatten()
    .find(|session| !session.is_empty())
    .filter(|session| session.len() <= MAX_SESSION_LENGTH)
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

impl<C, R, T, S, M> Collector<C, R, T, S, M>
where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    // async_pre_call_deployment_hook: attach a pending capture, or retire a retried attempt.
    pub async fn pre_call(
        &self,
        log: &mut BaselineLog,
        request: &PreCallRequest<'_>,
        resolution: &ResolutionContext<'_>,
    ) {
        if request.internal_call {
            return;
        }
        if log.context.is_some() {
            self.invalidate(log, "retried_request");
            return;
        }
        let (Some(route), session_id) = (request.route, session(request)) else {
            return;
        };
        if request.caller_hash.is_empty() {
            return;
        }
        let Some(deployment) = self.router.deployment(&route.baseline_deployment_id) else {
            return;
        };
        let target = match resolve_baseline_target(
            &deployment.litellm_params,
            &self.anthropic,
            resolution,
        ) {
            Ok(target) => PredictionTarget::Native(target),
            Err(reason) => PredictionTarget::Unsupported(reason),
        };
        let prices = self
            .router
            .prices(Some(&route.baseline_deployment_id), &route.baseline_model)
            .await;
        let mut scope_value = vec![
            Json::Text(request.caller_hash.to_owned()),
            Json::Text(session_id.to_owned()),
            Json::Text(route.router_name.clone()),
            Json::Text(route.baseline_deployment_id.clone()),
            Json::Object(deployment.litellm_params.clone()),
        ];
        scope_value.push(match &prices {
            Some(prices) => Json::Object(prices.clone()),
            None => Json::Null,
        });
        let capture = CapturedObservation {
            scope: format!("{SCOPE_PREFIX}{}", digest(&Json::List(scope_value))),
            api_key_hash: request.caller_hash.to_owned(),
            session_id: session_id.to_owned(),
            router_name: route.router_name.clone(),
            baseline_model: route.baseline_model.clone(),
            model: match &target {
                PredictionTarget::Native(target) => target.model.clone(),
                PredictionTarget::Unsupported(_) => route.baseline_model.clone(),
            },
            prices,
            observation: BaselineObservation {
                request_id: request.request_id.to_owned(),
                started_at: request.started_at,
                available_at: request.started_at,
                outcome: Outcome::Uncertain,
                baseline_equivalent: false,
                usage: None,
                plan: None,
                minimum_cache_tokens: 0,
                reason: Some("incomplete_response".to_owned()),
            },
        };
        let generation = self
            .generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        log.context = Some(BaselineContext {
            capture,
            target,
            baseline_deployment_id: route.baseline_deployment_id.clone(),
            invalidated: None,
            generation,
        });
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
                let current = log
                    .context
                    .as_ref()
                    .is_some_and(|current| current.generation == context.generation);
                if current {
                    log.observation = Some(capture);
                }
            }
            None => self.invalidate(log, "observation_unavailable"),
        }
    }

    async fn capture(
        &self,
        context: &BaselineContext,
        event: &CompletionEvent<'_>,
    ) -> Option<CapturedObservation> {
        let original = &context.capture.observation;
        if event.cache_hit {
            let mut result = context.capture.clone();
            result.observation.outcome = Outcome::ResponseCache;
            result.observation.reason = Some("response_cache_hit".to_owned());
            return Some(result);
        }
        let complete = event.provider == "anthropic"
            && event.status_code == 200
            && (!event.stream || event.prompt_cache_response_complete);
        let started = original.started_at;
        let available = event.completion_start_time;
        let now = self.clock.now();
        let invalidated = context.invalidated.as_deref();
        if invalidated.is_some() || !complete || !(started <= available && available <= now) {
            let reason = invalidated.unwrap_or("incomplete_response");
            return Some(uncertain(&context.capture, started.max(now), reason));
        }
        let target = match &context.target {
            PredictionTarget::Unsupported(reason) => {
                return Some(uncertain(&context.capture, available, reason.reason()));
            }
            PredictionTarget::Native(target) => {
                if !supported_baseline_recipient(target, &event.wire, &self.anthropic) {
                    return Some(uncertain(
                        &context.capture,
                        available,
                        "unsupported_baseline_recipient",
                    ));
                }
                target
            }
        };
        let body: Json = serde_json::from_str(event.body).ok()?;
        let Json::Object(fields) = &body else {
            return None;
        };
        let same = event.router_model_id == Some(context.baseline_deployment_id.as_str())
            && text_of(fields.get("model")).is_some_and(|model| model == target.model.as_str());
        let (plan, reason) = self
            .plan(target, &event.wire, event.body, event.usage)
            .await;
        let minimum = self.minimum.minimum_tokens(&target.model);
        let mut result = context.capture.clone();
        result.observation = BaselineObservation {
            request_id: original.request_id.clone(),
            started_at: started,
            available_at: available,
            outcome: Outcome::Complete,
            baseline_equivalent: same,
            usage: event.usage.cloned(),
            plan,
            minimum_cache_tokens: minimum,
            reason,
        };
        Some(result)
    }
}
