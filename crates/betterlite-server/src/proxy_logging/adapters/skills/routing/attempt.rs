use super::{provider_for, write_deployment};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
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
impl SkillsRouting {
    pub(in crate::proxy_logging::adapters::skills) fn anthropic_messages(
        &self,
        data: JsonMap,
    ) -> ChainFuture<'_> {
        Box::pin(async move {
            let mut walk = Walk(0_i64, attempts::AttemptedTargets::default());
            self.dispatch_chain(data, &mut walk).await
        })
    }
    fn dispatch_chain<'a>(&'a self, data: JsonMap, walk: &'a mut Walk) -> ChainFuture<'a> {
        Box::pin(async move {
            let model = model_of(&data);
            match self.attempt_with_retries(&data, &model).await {
                Ok(outcome) => Ok(outcome),
                Err(error) => self.try_fallbacks(error, &data, walk).await,
            }
        })
    }
    async fn attempt_with_retries(
        &self,
        data: &JsonMap,
        model: &str,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let mut latest = match self.attempt_once(data, model).await {
            Ok(outcome) => return Ok(outcome),
            Err(failure) => failure,
        };
        let timings = self.schedule(data, model, &latest);
        let Some((retries, policy_applies, mut availability)) = timings else {
            return Err(latest.0);
        };
        for attempted in 1_i64..=retries {
            self.wait_retry(attempted, retries, &availability).await;
            latest = match self.attempt_once(data, model).await {
                Ok(outcome) => return Ok(outcome),
                Err(failure) => failure,
            };
            availability = self.availability(model);
            let (class, status) = classify(&latest.0);
            let decision = eligibility::decide(class, status, &availability);
            if !policy_applies && matches!(decision, eligibility::RetryDecision::Stop(_)) {
                return Err(latest.0);
            }
        }
        Err(latest.0)
    }
    fn schedule(
        &self,
        data: &JsonMap,
        model: &str,
        failed: &AttemptFailure,
    ) -> Option<(i64, bool, Availability)> {
        let deployment = failed.1?;
        let (class, status) = classify(&failed.0);
        let counts = policy::RetryCounts {
            request: data.get("num_retries").and_then(JsonValue::as_i64),
            router: self.retry.num_retries,
            deployment: self.deployment_retries.get(deployment).copied().flatten(),
        };
        let planned = policy::plan(counts, &self.retry.policies, class, status, Some(model));
        let availability = self.availability(model);
        let decision = eligibility::decide(class, status, &availability);
        if !planned.policy_applies && matches!(decision, eligibility::RetryDecision::Stop(_)) {
            return None;
        }
        Some((planned.num_retries, planned.policy_applies, availability))
    }
    async fn wait_retry(&self, attempted: i64, retries: i64, availability: &Availability) {
        let remaining = retries.saturating_sub(attempted).saturating_add(1_i64);
        let timing = backoff::RetryTiming {
            remaining_retries: remaining,
            max_retries: retries,
        };
        let seconds = {
            let lock = self.executor.random.lock();
            let mut random = lock.unwrap_or_else(PoisonError::into_inner);
            let backoff = &self.retry.backoff;
            backoff::sleep_before_retry(backoff, timing, availability, None, &mut *random)
        };
        if let Ok(delay) = Duration::try_from_secs_f64(seconds) {
            sleep(delay).await;
        }
    }
    async fn attempt_once(&self, data: &JsonMap, model: &str) -> AttemptOutcome {
        let found = self.resolve(model, request_team_id(data));
        let resolved = found.map_err(|error| AttemptFailure(error, None))?;
        let mut call = data.clone();
        let declared = self.declared.get(resolved.index).and_then(Option::as_deref);
        let catalog = self.executor.bundled_catalog.as_ref();
        let deployment_model = &resolved.deployment.litellm_model;
        let provider = provider_for(
            declared,
            deployment_model,
            catalog,
            &self.environment,
            &self.registry,
        );
        write_deployment(
            &mut call,
            resolved.deployment,
            &resolved.model,
            provider.as_deref(),
        );
        match self.dispatch.dispatch(call).await {
            Ok(mut outcome) => {
                let hidden = outcome.hidden_mut();
                let id = resolved.deployment.model_id.clone();
                hidden.insert(String::from("model_id"), JsonValue::String(id));
                let base = resolved.deployment.api_base.clone();
                hidden.insert(String::from("api_base"), JsonValue::String(base));
                Ok(outcome)
            }
            Err(error) => Err(AttemptFailure(error, Some(resolved.index))),
        }
    }
    async fn try_fallbacks<'route>(
        &'route self,
        error: MessagesCallError,
        data: &JsonMap,
        walk: &'route mut Walk,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let Some((next_depth, resolved)) = self.fallback_targets(&error, data, walk) else {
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
            match self.dispatch_chain(next, &mut *walk).await {
                Ok(outcome) => return Ok(outcome),
                Err(failure) => latest = failure,
            }
        }
        Err(latest)
    }
    fn fallback_targets<'route>(
        &'route self,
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
            ordinary: &self.fallbacks.fallbacks,
            context_window: &self.fallbacks.context_window_fallbacks,
            content_policy: &self.fallbacks.content_policy_fallbacks,
            budget: plan::FallbackBudget {
                depth: walk.0,
                max_fallbacks: self.fallbacks.max_fallbacks,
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
            catalog: self.executor.bundled_catalog.as_ref(),
            known_model_names: &self.model_names,
            custom_providers: &custom,
            environment: &self.environment,
            registry: &self.registry,
        };
        let resolved = plan::resolve_chain(selected, &lookup, &names, &walk.1)?;
        resolved.has_unattempted.then_some((next_depth, resolved))
    }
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
        let (name, status) = (failure.error_type.as_deref(), failure.status);
        let class = name
            .and_then(named_class)
            .unwrap_or_else(|| class_for_status(status));
        return (class, status);
    }
    let status = Some(error.status());
    (class_for_status(status), status)
}
pub(crate) fn named_class(name: &str) -> Option<FailureClass> {
    match name {
        "ContextWindowExceededError" => Some(FailureClass::ContextWindowExceeded),
        "ContentPolicyViolationError" => Some(FailureClass::ContentPolicyViolation),
        "Timeout" | "TimeoutError" => Some(FailureClass::Timeout),
        "RateLimitError" | "rate_limit_error" => Some(FailureClass::RateLimit),
        "AuthenticationError" | "authentication_error" => Some(FailureClass::Authentication),
        "BadRequestError" | "invalid_request_error" => Some(FailureClass::BadRequest),
        "NotFoundError" => Some(FailureClass::NotFound),
        "PermissionDeniedError" | "permission_error" => Some(FailureClass::PermissionDenied),
        "ServiceUnavailableError" => Some(FailureClass::ServiceUnavailable),
        "InternalServerError" | "internal_server_error" => Some(FailureClass::InternalServer),
        "UnsupportedParamsError" => Some(FailureClass::UnsupportedParams),
        "MidStreamFallbackError" => Some(FailureClass::MidStreamFallback),
        _ => None,
    }
}
pub(crate) fn class_for_status(status: Option<u16>) -> FailureClass {
    match status {
        Some(401_u16) => FailureClass::Authentication,
        Some(403_u16) => FailureClass::PermissionDenied,
        Some(404_u16) => FailureClass::NotFound,
        Some(408_u16) | Some(504_u16) => FailureClass::Timeout,
        Some(422_u16) => FailureClass::UnprocessableEntity,
        Some(429_u16) => FailureClass::RateLimit,
        Some(502_u16) => FailureClass::BadGateway,
        Some(503_u16) => FailureClass::ServiceUnavailable,
        Some(500_u16..=u16::MAX) => FailureClass::InternalServer,
        Some(_) => FailureClass::BadRequest,
        None => FailureClass::Unclassified,
    }
}
