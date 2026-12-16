use super::resolve::{availability_of, resolve};
use super::{SkillsRouting, provider_for, write_deployment};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::cooldown_decisions::failure::FailureClass;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_plans::{attempts, chains, groups, plan};
use betterlite_router::retry_policy::eligibility::{self, Availability};
use betterlite_router::retry_policy::{backoff, policy};
use betterlite_router::router_predicates::JsonMap as RouterJsonMap;
use std::{collections::BTreeSet, future::Future, pin::Pin, sync::PoisonError, time::Duration};
use tokio::time::sleep;
type RouteResult = Result<MessagesOutcome, MessagesCallError>;
type ChainFuture<'route> = Pin<Box<dyn Future<Output = RouteResult> + Send + 'route>>;
type AttemptOutcome = Result<MessagesOutcome, AttemptFailure>;
struct AttemptFailure(MessagesCallError, Option<usize>);
struct Walk(i64, attempts::AttemptedTargets);
pub(in crate::proxy_logging::adapters::skills) fn anthropic_messages(
    routing: &SkillsRouting,
    data: JsonMap,
) -> ChainFuture<'_> {
    Box::pin(async move {
        let mut walk = Walk(0_i64, attempts::AttemptedTargets::default());
        dispatch_chain(routing, data, &mut walk).await
    })
}
fn dispatch_chain<'route>(
    routing: &'route SkillsRouting,
    data: JsonMap,
    walk: &'route mut Walk,
) -> ChainFuture<'route> {
    Box::pin(async move {
        let model = model_of(&data);
        match attempt_with_retries(routing, &data, &model).await {
            Ok(outcome) => Ok(outcome),
            Err(error) => try_fallbacks(routing, error, &data, walk).await,
        }
    })
}
async fn attempt_with_retries(
    routing: &SkillsRouting,
    data: &JsonMap,
    model: &str,
) -> Result<MessagesOutcome, MessagesCallError> {
    let mut latest = match attempt_once(routing, data, model).await {
        Ok(outcome) => return Ok(outcome),
        Err(failure) => failure,
    };
    let timings = schedule(routing, data, model, &latest);
    let Some((retries, policy_applies, mut availability)) = timings else {
        return Err(latest.0);
    };
    for attempted in 1_i64..=retries {
        wait_retry(routing, attempted, retries, &availability).await;
        latest = match attempt_once(routing, data, model).await {
            Ok(outcome) => return Ok(outcome),
            Err(failure) => failure,
        };
        availability = availability_of(routing, model);
        let (class, status) = classify(&latest.0);
        let decision = eligibility::decide(class, status, &availability);
        if !policy_applies && matches!(decision, eligibility::RetryDecision::Stop(_)) {
            return Err(latest.0);
        }
    }
    Err(latest.0)
}
fn schedule(
    routing: &SkillsRouting,
    data: &JsonMap,
    model: &str,
    failed: &AttemptFailure,
) -> Option<(i64, bool, Availability)> {
    let deployment = failed.1?;
    let (class, status) = classify(&failed.0);
    let deployment_retries = &routing.deployment_retries;
    let counts = policy::RetryCounts {
        request: data.get("num_retries").and_then(JsonValue::as_i64),
        router: routing.retry.num_retries,
        deployment: deployment_retries.get(deployment).copied().flatten(),
    };
    let planned = policy::plan(counts, &routing.retry.policies, class, status, Some(model));
    let availability = availability_of(routing, model);
    let decision = eligibility::decide(class, status, &availability);
    if !planned.policy_applies && matches!(decision, eligibility::RetryDecision::Stop(_)) {
        return None;
    }
    Some((planned.num_retries, planned.policy_applies, availability))
}
async fn wait_retry(
    routing: &SkillsRouting,
    attempted: i64,
    retries: i64,
    availability: &Availability,
) {
    let remaining = retries.saturating_sub(attempted).saturating_add(1_i64);
    let timing = backoff::RetryTiming {
        remaining_retries: remaining,
        max_retries: retries,
    };
    let seconds = {
        let random = &routing.executor.random;
        let mut guard = random.lock().unwrap_or_else(PoisonError::into_inner);
        let backoff = &routing.retry.backoff;
        backoff::sleep_before_retry(backoff, timing, availability, None, &mut *guard)
    };
    if let Ok(delay) = Duration::try_from_secs_f64(seconds) {
        sleep(delay).await;
    }
}
async fn attempt_once(routing: &SkillsRouting, data: &JsonMap, model: &str) -> AttemptOutcome {
    let found = resolve(routing, model, request_team_id(data));
    let resolved = found.map_err(|error| AttemptFailure(error, None))?;
    let mut call = data.clone();
    let declared = routing.declared.get(resolved.0).and_then(Option::as_deref);
    let catalog = routing.executor.bundled_catalog.as_ref();
    let deployment_model = &resolved.1.litellm_model;
    let provider = provider_for(
        declared,
        deployment_model,
        catalog,
        &routing.environment,
        &routing.registry,
    );
    write_deployment(&mut call, resolved.1, &resolved.2, provider.as_deref());
    match routing.dispatch.dispatch(call).await {
        Ok(mut outcome) => {
            let hidden = outcome.hidden_mut();
            let id = resolved.1.model_id.clone();
            hidden.insert(String::from("model_id"), JsonValue::String(id));
            let base = resolved.1.api_base.clone();
            hidden.insert(String::from("api_base"), JsonValue::String(base));
            Ok(outcome)
        }
        Err(error) => Err(AttemptFailure(error, Some(resolved.0))),
    }
}
async fn try_fallbacks<'route>(
    routing: &'route SkillsRouting,
    error: MessagesCallError,
    data: &JsonMap,
    walk: &'route mut Walk,
) -> Result<MessagesOutcome, MessagesCallError> {
    let Some((next_depth, resolved)) = fallback_targets(routing, &error, data, walk) else {
        return Err(error);
    };
    walk.0 = next_depth;
    let mut latest = error;
    for target in resolved.targets {
        let key = attempts::attempt_key(target);
        if !walk.1.keys.insert(key) {
            continue;
        }
        let mut next = data.clone();
        apply_target(&mut next, target);
        match dispatch_chain(routing, next, &mut *walk).await {
            Ok(outcome) => return Ok(outcome),
            Err(failure) => latest = failure,
        }
    }
    Err(latest)
}
fn fallback_targets<'route>(
    routing: &'route SkillsRouting,
    error: &MessagesCallError,
    data: &JsonMap,
    walk: &mut Walk,
) -> Option<(i64, plan::ResolvedChain<'route>)> {
    let state = request_metadata(&metadata_map(data));
    let disabled = matches!(data.get("disable_fallbacks"), Some(JsonValue::Bool(true)));
    if groups::fallbacks_disabled_for_request(&state, disabled) {
        return None;
    }
    let model = model_of(data);
    let lookup = groups::fallback_lookup_groups(&state, Some(&model));
    let chains = plan::SelectedChains {
        ordinary: &routing.fallbacks.fallbacks,
        context_window: &routing.fallbacks.context_window_fallbacks,
        content_policy: &routing.fallbacks.content_policy_fallbacks,
        budget: plan::FallbackBudget {
            depth: walk.0,
            max_fallbacks: routing.fallbacks.max_fallbacks,
        },
    };
    let plan::DepthOutcome::Continue { next_depth } = plan::advance_depth(chains.budget) else {
        return None;
    };
    let (class, _status) = classify(error);
    let selected = select_chain(&chains, class);
    let failed = groups::get_pre_routing_selection(&state).unwrap_or(&model);
    let _inserted = walk.1.keys.insert(failed.to_owned());
    let custom = BTreeSet::new();
    let names = chains::ProviderNames {
        catalog: routing.executor.bundled_catalog.as_ref(),
        known_model_names: &routing.model_names,
        custom_providers: &custom,
        environment: &routing.environment,
        registry: &routing.registry,
    };
    let resolved = plan::resolve_chain(selected, &lookup, &names, &walk.1)?;
    resolved.has_unattempted.then_some((next_depth, resolved))
}
fn select_chain<'plan>(
    chains: &plan::SelectedChains<'plan>,
    class: FailureClass,
) -> &'plan [FallbackChainEntry] {
    if class == FailureClass::ContextWindowExceeded && !chains.context_window.is_empty() {
        return chains.context_window;
    }
    if class == FailureClass::ContentPolicyViolation && !chains.content_policy.is_empty() {
        return chains.content_policy;
    }
    chains.ordinary
}
fn model_of(data: &JsonMap) -> String {
    data.get("model")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned()
}
fn request_team_id(data: &JsonMap) -> Option<&str> {
    for key in ["metadata", "litellm_metadata"] {
        if let Some(JsonValue::Object(fields)) = data.get(key)
            && let Some(JsonValue::String(team)) = fields.get("user_api_key_team_id")
            && !team.is_empty()
        {
            return Some(team.as_str());
        }
    }
    None
}
fn metadata_map(data: &JsonMap) -> RouterJsonMap {
    let mut map = RouterJsonMap::new();
    for key in ["metadata", "litellm_metadata"] {
        let Some(value) = data.get(key) else { continue };
        if let Ok(parsed) = serde_json::from_value::<Json>(value.clone()) {
            map.insert(key.to_owned(), parsed);
        }
    }
    map
}
fn apply_target(data: &mut JsonMap, target: &FallbackTarget) {
    let _previous = data.remove("_target_order");
    let model = match target {
        FallbackTarget::Model(model) => model.clone(),
        FallbackTarget::Parameters(parameters) => {
            for (key, value) in &parameters.parameters {
                data.insert(key.clone(), value.clone());
            }
            parameters.model.clone()
        }
    };
    data.insert(String::from("model"), JsonValue::String(model));
}
fn classify(error: &MessagesCallError) -> (FailureClass, Option<u16>) {
    if let MessagesCallError::Call(failure) = error {
        let status = failure.status;
        let class = error_class(failure.error_type.as_deref(), status);
        return (class, status);
    }
    let status = Some(error.status());
    (error_class(None, status), status)
}
pub(crate) fn error_class(name: Option<&str>, status: Option<u16>) -> FailureClass {
    match name {
        Some("ContextWindowExceededError") => FailureClass::ContextWindowExceeded,
        Some("ContentPolicyViolationError") => FailureClass::ContentPolicyViolation,
        Some("Timeout" | "TimeoutError") => FailureClass::Timeout,
        Some("RateLimitError" | "rate_limit_error") => FailureClass::RateLimit,
        Some("AuthenticationError" | "authentication_error") => FailureClass::Authentication,
        Some("BadRequestError" | "invalid_request_error") => FailureClass::BadRequest,
        Some("NotFoundError") => FailureClass::NotFound,
        Some("PermissionDeniedError" | "permission_error") => FailureClass::PermissionDenied,
        Some("ServiceUnavailableError") => FailureClass::ServiceUnavailable,
        Some("InternalServerError" | "internal_server_error") => FailureClass::InternalServer,
        Some("UnsupportedParamsError") => FailureClass::UnsupportedParams,
        Some("MidStreamFallbackError") => FailureClass::MidStreamFallback,
        Some(_) | None => match status {
            Some(401_u16) => FailureClass::Authentication,
            Some(403_u16) => FailureClass::PermissionDenied,
            Some(404_u16) => FailureClass::NotFound,
            Some(408_u16 | 504_u16) => FailureClass::Timeout,
            Some(422_u16) => FailureClass::UnprocessableEntity,
            Some(429_u16) => FailureClass::RateLimit,
            Some(502_u16) => FailureClass::BadGateway,
            Some(503_u16) => FailureClass::ServiceUnavailable,
            Some(500_u16..=u16::MAX) => FailureClass::InternalServer,
            Some(_) => FailureClass::BadRequest,
            None => FailureClass::Unclassified,
        },
    }
}
