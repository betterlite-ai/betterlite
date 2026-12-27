use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use rand::Rng;

use crate::fallback_attempts::engine::{
    AttemptState, ChainHop, FailedHop, FallbackSuccessors, Walk, async_function_with_fallbacks,
};
use crate::fallback_attempts::error::FallbackError;
use crate::fallback_attempts::hops::{
    FallbackAccessCheck, FallbackBudgetCheck, HopCheck, HopSource, handler_name,
};
use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::{
    PROVIDER_SCOPED_CREATIONS, apply_target, references_provider_resource, stamp_hop_metadata,
    target_model_group,
};
use crate::fallback_observations::error_info::{FallbackErrorInfo, fallback_error_info};
use crate::fallback_observations::headers::attach_fallback_headers;
use crate::fallback_observations::observer::{FallbackEvent, FallbackOutcome, log_fallback_event};
use crate::fallback_plans::attempts::attempt_key;
use crate::fallback_plans::groups::get_pre_routing_selection;
use crate::router_core::headers::Response;
use crate::router_predicates::JsonMap;

// The failure this level walks: the group it failed on, its selection and the exception its events report.
struct Level {
    metadata_key: &'static str,
    same_model_group_only: bool,
    failed_model_group: Option<String>,
    selection: Option<String>,
    original_model_group: Option<String>,
    include: bool,
    max_fallbacks: i64,
    exception: ErrorClass,
    errors: Vec<FallbackErrorInfo>,
}

impl Level {
    fn new(failed: &FailedHop<'_>) -> Self {
        let state = metadata::request_metadata(failed.request);
        let selection = get_pre_routing_selection(&state).map(str::to_owned);
        let handler = handler_name(failed.request, "original_function");
        let generic = handler_name(failed.request, "original_generic_function");
        let same_model_group_only = references_provider_resource(handler, generic, failed.request)
            || handler.is_some_and(|name| PROVIDER_SCOPED_CREATIONS.contains(&name));
        let errors = if failed.include_fallback_errors {
            vec![fallback_error_info(&failed.error.class())]
        } else {
            Vec::new()
        };
        Self {
            metadata_key: metadata::router_metadata_key(handler),
            same_model_group_only,
            failed_model_group: selection.clone().or_else(|| failed.group.clone()),
            selection,
            original_model_group: failed.group.clone(),
            include: failed.include_fallback_errors,
            max_fallbacks: failed.max_fallbacks,
            exception: failed.error.class(),
            errors,
        }
    }

    fn event<'level>(&'level self, request: &'level JsonMap) -> FallbackEvent<'level> {
        FallbackEvent {
            original_model_group: self.original_model_group.as_deref().unwrap_or_default(),
            request,
            exception: &self.exception,
        }
    }
}

// run_async_fallback: every authorized target in the chain, in order, until one answers.
pub async fn run_async_fallback<S, D, R>(
    source: &mut S,
    successors: &mut D,
    hop: ChainHop<'_, '_>,
    walk: &mut Walk<'_, '_>,
    random: &mut R,
) -> Result<Response, FallbackError>
where
    S: HopSource + Send,
    D: FallbackSuccessors,
    R: Rng + Send,
{
    let ChainHop { failed, chain } = hop;
    // ### BASE CASE ### MAX FALLBACK DEPTH REACHED
    if failed.depth >= failed.max_fallbacks {
        return Err(failed.error);
    }
    let mut level = Level::new(&failed);
    if let Some(field) = walk.state.attempted_field {
        failed.request.shift_remove(field);
    }
    if let Some(failed_group) = &level.failed_model_group {
        walk.state.attempted.keys.insert(failed_group.clone());
    }
    let mut runner = Runner {
        source,
        successors,
        random,
    };
    let FailedHop {
        request,
        error,
        depth: start_depth,
        ..
    } = failed;
    let mut latest = error;
    let mut depth = start_depth;
    for target in chain {
        let Some((next, key)) =
            prepare_target(target, request, depth.saturating_add(1), &level, walk).await?
        else {
            continue;
        };
        depth = depth.saturating_add(1);
        let parent = walk.state.current_target.replace(key);
        let outcome = try_target(&mut runner, next, depth, &mut level, walk).await;
        walk.state.current_target = parent;
        match outcome {
            Ok(response) => return Ok(response),
            Err(failure) => latest = failure,
        }
    }
    Err(latest)
}

// the three parts of the call the recursion needs, so a target attempt stays under the argument limit
struct Runner<'run, S, D, R> {
    source: &'run mut S,
    successors: &'run mut D,
    random: &'run mut R,
}

// One target's recursive call, with the fallback headers and the event every attempt reports.
async fn try_target<S, D, R>(
    runner: &mut Runner<'_, S, D, R>,
    mut next: JsonMap,
    depth: i64,
    level: &mut Level,
    walk: &mut Walk<'_, '_>,
) -> Result<Response, FallbackError>
where
    S: HopSource + Send,
    D: FallbackSuccessors,
    R: Rng + Send,
{
    let answer = async_function_with_fallbacks(
        &mut *runner.source,
        &mut *runner.successors,
        &mut next,
        walk,
        &mut *runner.random,
    )
    .await;
    match answer {
        Ok(response) => {
            let errors = level.include.then_some(level.errors.as_slice());
            let headers =
                attach_fallback_headers(response, u32::try_from(depth).unwrap_or(u32::MAX), errors);
            let event = level.event(&next);
            log_fallback_event(walk.run.observers, FallbackOutcome::Success, event).await;
            Ok(headers)
        }
        Err(error) => {
            level.errors.push(fallback_error_info(&error.class()));
            let event = level.event(&next);
            log_fallback_event(walk.run.observers, FallbackOutcome::Failure, event).await;
            if let Some(cooldown) = walk.run.cooldown {
                cooldown.failed_target(&next, &error).await;
            }
            Err(error)
        }
    }
}

// every check a target passes before it earns a provider call, in LiteLLM's order
async fn eligible(
    target: &FallbackTarget,
    request: &JsonMap,
    level: &Level,
    walk: &mut Walk<'_, '_>,
) -> Option<String> {
    let group = target_model_group(target);
    // `mg == failed_model_group`: a configured dict entry re-targets the failed group with its own parameters
    if matches!(target, FallbackTarget::Model(name) if level.failed_model_group.as_deref() == Some(name.as_str()))
    {
        return None;
    }
    if level.same_model_group_only && level.original_model_group.as_deref() != Some(group) {
        return None;
    }
    let checks = walk.run.access.is_some() || walk.run.budget.is_some();
    let restored = (checks && walk.state.attempted_field.is_some())
        .then(|| dispatch_request(request, walk.state));
    let hop = HopCheck {
        request: restored.as_ref().unwrap_or(request),
        caller: walk.run.caller,
    };
    if !authorized(walk.run.access, target, level, &hop).await {
        return None;
    }
    if !within_budget(walk.run.budget, target, level, &hop).await {
        return None;
    }
    let key = attempt_key(target);
    walk.state.attempted.keys.insert(key.clone()).then_some(key)
}

// One target's hop request, or nothing when the target is skipped before any provider call.
async fn prepare_target(
    target: &FallbackTarget,
    request: &JsonMap,
    depth: i64,
    level: &Level,
    walk: &mut Walk<'_, '_>,
) -> Result<Option<(JsonMap, String)>, FallbackError> {
    let Some(key) = eligible(target, request, level, walk).await else {
        return Ok(None);
    };
    let mut next = request.clone();
    apply_target(&mut next, target)?;
    stamp_hop_metadata(
        &mut next,
        level.metadata_key,
        level.original_model_group.as_deref().unwrap_or_default(),
        depth,
    )?;
    next.insert(
        String::from("fallback_depth"),
        Json::Number(serde_json::Number::from(depth)),
    );
    next.insert(
        String::from("max_fallbacks"),
        Json::Number(serde_json::Number::from(level.max_fallbacks)),
    );
    if level.include {
        next.insert(String::from("include_fallback_errors"), Json::Bool(true));
    }
    Ok(Some((next, key)))
}

// _is_fallback_target_authorized: the failed group and a pre-routing repeat need no authorization
async fn authorized(
    check: Option<&dyn FallbackAccessCheck>,
    target: &FallbackTarget,
    level: &Level,
    hop: &HopCheck<'_>,
) -> bool {
    let Some(access) = check else {
        return true;
    };
    let group = target_model_group(target);
    if level.original_model_group.as_deref() == Some(group)
        || level.selection.as_deref() == Some(group)
    {
        return true;
    }
    access.authorized(group, hop).await
}

// _is_fallback_target_within_budget: only a repeat of the failed group skips the recheck
async fn within_budget(
    check: Option<&dyn FallbackBudgetCheck>,
    target: &FallbackTarget,
    level: &Level,
    hop: &HopCheck<'_>,
) -> bool {
    let group = target_model_group(target);
    let repeat = level.original_model_group.as_deref() == Some(group);
    match check {
        Some(budget) => repeat || budget.within_budget(group, hop).await,
        None => true,
    }
}

pub(super) fn dispatch_request(request: &JsonMap, state: &AttemptState) -> JsonMap {
    let mut materialized = request.clone();
    for (key, value) in &state.deferred {
        materialized
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
    if let (Some(field), Some(current)) = (state.attempted_field, &state.current_target) {
        let keys = state
            .attempted
            .keys
            .iter()
            .filter(|key| *key != current)
            .cloned()
            .map(Json::Text)
            .collect();
        materialized.insert(String::from(field), Json::List(keys));
    }
    materialized
}
