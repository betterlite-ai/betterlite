use std::sync::atomic::Ordering;

use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_prediction_targets::plan_counting::ThinkingCacheSupport;
use betterlite_anthropic::cache_prediction_targets::target::{
    NativePredictionTarget, resolve_baseline_target, supported_baseline_recipient,
};
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_models::baseline_history::model::{BaselineObservation, Outcome};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::ResolutionContext;

use crate::deployment_identity::spec::DeploymentSpec;

use super::counting;
use super::{
    BaselineContext, BaselineRouter, CapturedObservation, Clock, Collector, CompletionEvent,
    MAX_SESSION_LENGTH, PreCallRequest, PredictionTarget, RouteStamp, SCOPE_PREFIX, TokenCounter,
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

pub(super) fn uncertain(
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

enum Admission<'context> {
    Native(&'context NativePredictionTarget),
    Uncertain {
        available_at: f64,
        reason: &'context str,
    },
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

pub(super) async fn context<C, R, T, S, M>(
    collector: &Collector<C, R, T, S, M>,
    request: &PreCallRequest<'_>,
    resolution: &ResolutionContext<'_>,
) -> Option<BaselineContext>
where
    R: BaselineRouter,
    Collector<C, R, T, S, M>: Sync,
{
    let (route, session_id) = eligible(request)?;
    let deployment = collector.router.deployment(&route.baseline_deployment_id)?;
    let target = prediction_target(&deployment, &collector.anthropic, resolution);
    let prices = collector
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
    let generation = collector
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

fn checked_target<'context, C, R, T, S, M>(
    collector: &Collector<C, R, T, S, M>,
    context: &'context BaselineContext,
    event: &CompletionEvent<'_>,
) -> Admission<'context> {
    let available_at = event.completion_start_time;
    match &context.target {
        PredictionTarget::Unsupported(reason) => Admission::Uncertain {
            available_at,
            reason: reason.reason(),
        },
        PredictionTarget::Native(target) => {
            if supported_baseline_recipient(target, &event.wire, &collector.anthropic) {
                Admission::Native(target)
            } else {
                Admission::Uncertain {
                    available_at,
                    reason: "unsupported_baseline_recipient",
                }
            }
        }
    }
}

async fn complete_capture<C, R, T, S, M>(
    collector: &Collector<C, R, T, S, M>,
    context: &BaselineContext,
    event: &CompletionEvent<'_>,
    target: &NativePredictionTarget,
) -> Option<CapturedObservation>
where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    let body: Json = serde_json::from_str(event.body).ok()?;
    let Json::Object(fields) = &body else {
        return None;
    };
    let same = event.router_model_id == Some(context.baseline_deployment_id.as_str())
        && matches!(
            fields.get("model"),
            Some(Json::Text(model)) if model.as_str() == target.model.as_str()
        );
    let (plan, reason) =
        counting::plan(collector, target, &event.wire, event.body, event.usage).await;
    let minimum = collector.minimum.minimum_tokens(&target.model);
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

fn admitted<'context, C, R, T, S, M>(
    collector: &Collector<C, R, T, S, M>,
    context: &'context BaselineContext,
    event: &CompletionEvent<'_>,
) -> Admission<'context>
where
    C: Clock,
{
    let started = context.capture.observation.started_at;
    let now = collector.clock.now();
    let complete = event.provider == "anthropic"
        && event.status_code == 200
        && (!event.stream || event.prompt_cache_response_complete);
    let within_window = (started..=now).contains(&event.completion_start_time);
    if context.invalidated.is_some() || !complete || !within_window {
        let reason = context
            .invalidated
            .as_deref()
            .unwrap_or("incomplete_response");
        return Admission::Uncertain {
            available_at: started.max(now),
            reason,
        };
    }
    checked_target(collector, context, event)
}

pub(super) async fn capture<C, R, T, S, M>(
    collector: &Collector<C, R, T, S, M>,
    context: &BaselineContext,
    event: &CompletionEvent<'_>,
) -> Option<CapturedObservation>
where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    if event.cache_hit.0 {
        return Some(response_cache_capture(context));
    }
    match admitted(collector, context, event) {
        Admission::Native(target) => complete_capture(collector, context, event, target).await,
        Admission::Uncertain {
            available_at,
            reason,
        } => Some(uncertain(&context.capture, available_at, reason)),
    }
}
