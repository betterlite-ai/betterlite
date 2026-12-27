use std::borrow::Borrow;

use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use rand::Rng;

use crate::fallback_attempts::engine::{
    ChainHop, FailedHop, FallbackSuccessors, Walk, async_function_with_fallbacks,
};
use crate::fallback_attempts::error::FallbackError;
use crate::fallback_attempts::hops::{HopCheck, HopSource, handler_name};
use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::{
    PROVIDER_SCOPED_CREATIONS, apply_target, references_provider_resource, stamp_hop_metadata,
    target_model_group,
};
use crate::fallback_observations::error_info::{FallbackErrorInfo, fallback_error_info};
use crate::fallback_observations::headers::attach_fallback_headers;
use crate::fallback_observations::observer::{FallbackEvent, FallbackOutcome, log_fallback_event};
use crate::fallback_plans::attempts::{AttemptedTargets, attempt_key};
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
    fn new(failed: &FailedHop<'_>, attempted: &mut AttemptedTargets) -> Self {
        let state = metadata::request_metadata(failed.request);
        let selection = get_pre_routing_selection(&state).map(str::to_owned);
        let failed_model_group = selection.clone().or_else(|| failed.group.clone());
        attempted.keys.extend(failed_model_group.iter().cloned());
        let handler = handler_name(failed.request, "original_function");
        let generic = handler_name(failed.request, "original_generic_function");
        let same_model_group_only = references_provider_resource(handler, generic, failed.request)
            || handler.is_some_and(|name| PROVIDER_SCOPED_CREATIONS.contains(&name));
        let exception = failed.error.class();
        let errors = failed
            .include_fallback_errors
            .then(|| fallback_error_info(&exception));
        Self {
            metadata_key: metadata::router_metadata_key(handler),
            same_model_group_only,
            failed_model_group,
            selection,
            original_model_group: failed.group.clone(),
            include: failed.include_fallback_errors,
            max_fallbacks: failed.max_fallbacks,
            exception,
            errors: errors.into_iter().collect(),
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

pub async fn run_async_fallback<'plan, S, D, R, Targets>(
    source: &mut S,
    successors: &mut D,
    hop: ChainHop<'_, Targets>,
    walk: &mut Walk<'_, '_>,
    random: &mut R,
) -> Result<Response, FallbackError>
where
    S: HopSource + Send,
    D: FallbackSuccessors,
    R: Rng + Send,
    Targets: IntoIterator<IntoIter: Send, Item: Borrow<&'plan FallbackTarget> + Send> + Send,
{
    let ChainHop { failed, chain } = hop;
    if failed.depth >= failed.max_fallbacks {
        return Err(failed.error);
    }
    let mut level = Level::new(&failed, &mut walk.state.attempted);
    let mut runner = Runner {
        source,
        successors,
        random,
    };
    let (mut latest, mut depth) = (failed.error, failed.depth);
    for entry in chain {
        let target: &&FallbackTarget = entry.borrow();
        if !eligible(target, failed.request, &level, walk).await {
            continue;
        }
        depth = depth.saturating_add(1);
        let changes = prepare_target(target, failed.request, depth, &level)?;
        let result = try_target(&mut runner, failed.request, depth, &mut level, walk).await;
        changes.restore(failed.request);
        match result {
            Ok(response) => return Ok(response),
            Err(failure) => latest = failure,
        }
    }
    Err(latest)
}

struct Runner<'run, S, D, R> {
    source: &'run mut S,
    successors: &'run mut D,
    random: &'run mut R,
}

async fn try_target<S, D, R>(
    runner: &mut Runner<'_, S, D, R>,
    next: &mut JsonMap,
    depth: i64,
    level: &mut Level,
    walk: &mut Walk<'_, '_>,
) -> Result<Response, FallbackError>
where
    S: HopSource + Send,
    D: FallbackSuccessors,
    R: Rng + Send,
{
    walk.state.in_fallback = true;
    let answer = async_function_with_fallbacks(
        &mut *runner.source,
        &mut *runner.successors,
        next,
        walk,
        &mut *runner.random,
    )
    .await;
    let event = level.event(next);
    match answer {
        Ok(response) => {
            let errors = level.include.then_some(level.errors.as_slice());
            let headers =
                attach_fallback_headers(response, u32::try_from(depth).unwrap_or(u32::MAX), errors);
            log_fallback_event(walk.run.observers, FallbackOutcome::Success, event).await;
            Ok(headers)
        }
        Err(error) => {
            log_fallback_event(walk.run.observers, FallbackOutcome::Failure, event).await;
            level.errors.push(fallback_error_info(&error.class()));
            if let Some(cooldown) = walk.run.cooldown {
                cooldown.failed_target(next, &error).await;
            }
            Err(error)
        }
    }
}

async fn eligible(
    target: &FallbackTarget,
    request: &JsonMap,
    level: &Level,
    walk: &mut Walk<'_, '_>,
) -> bool {
    let group = target_model_group(target);
    // `mg == failed_model_group`: a configured dict entry re-targets the failed group with its own parameters
    if matches!(target, FallbackTarget::Model(name) if level.failed_model_group.as_deref() == Some(name.as_str()))
    {
        return false;
    }
    if level.original_model_group.as_deref() != Some(group) {
        if level.same_model_group_only {
            return false;
        }
        let hop = HopCheck {
            request,
            caller: walk.run.caller,
        };
        if let Some(access) = walk.run.access
            && level.selection.as_deref() != Some(group)
            && !access.authorized(group, &hop).await
        {
            return false;
        }
        if let Some(budget) = walk.run.budget
            && !budget.within_budget(group, &hop).await
        {
            return false;
        }
    }
    walk.state.attempted.keys.insert(attempt_key(target))
}

type SavedFields = Vec<(String, Option<Json>)>;

// Only overwritten fields need to survive a recursive call. Checks borrow the active request.
#[derive(Default)]
struct Changes {
    fields: SavedFields,
    buckets: Vec<(&'static str, SavedFields)>,
}

fn prepare_target(
    target: &FallbackTarget,
    request: &mut JsonMap,
    depth: i64,
    level: &Level,
) -> Result<Changes, FallbackError> {
    let mut next = JsonMap::new();
    apply_target(&mut next, target)?;
    let mut changes = Changes::default();
    for key in metadata::ROUTER_METADATA_BUCKETS {
        if next.contains_key(key) {
            continue;
        }
        if let Some(Json::Object(_)) = request.get(key) {
            changes.buckets.push((key, Vec::new()));
        } else if key == level.metadata_key
            && let Some(value) = request.get(key)
        {
            next.insert(key.to_owned(), value.clone());
        }
    }
    stamp_hop_metadata(
        &mut next,
        level.metadata_key,
        level.original_model_group.as_deref().unwrap_or_default(),
        depth,
    )?;
    let number = |count: i64| Json::Number(serde_json::Number::from(count));
    next.insert(String::from("fallback_depth"), number(depth));
    next.insert(String::from("max_fallbacks"), number(level.max_fallbacks));
    if level.include {
        next.insert(String::from("include_fallback_errors"), Json::Bool(true));
    }
    changes.apply(request, next);
    Ok(changes)
}

impl Changes {
    fn apply(&mut self, request: &mut JsonMap, mut next: JsonMap) {
        for (key, saved) in &mut self.buckets {
            let Some(Json::Object(fields)) = request.get_mut(*key) else {
                continue;
            };
            // begin_hop rewrites these controls in both buckets, even without a target stamp.
            for name in [
                metadata::PRE_ROUTING_SELECTED_MODEL_KEY,
                metadata::DISABLE_FALLBACKS_METADATA_KEY,
            ] {
                saved.push((name.to_owned(), fields.get(name).cloned()));
            }
            let Some(Json::Object(mut stamps)) = next.shift_remove(*key) else {
                continue;
            };
            if fields.contains_key(metadata::ORIGINAL_MODEL_GROUP_KEY) {
                stamps.shift_remove(metadata::ORIGINAL_MODEL_GROUP_KEY);
            }
            replace_fields(fields, stamps, saved);
        }
        if !next.contains_key("_target_order")
            && let Some(order) = request.shift_remove("_target_order")
        {
            self.fields
                .push((String::from("_target_order"), Some(order)));
        }
        replace_fields(request, next, &mut self.fields);
    }

    fn restore(self, request: &mut JsonMap) {
        for (key, saved) in self.buckets {
            if let Some(Json::Object(fields)) = request.get_mut(key) {
                restore_fields(fields, saved);
            }
        }
        restore_fields(request, self.fields);
    }
}

fn replace_fields(fields: &mut JsonMap, next: JsonMap, saved: &mut SavedFields) {
    for (key, value) in next {
        let previous = fields.insert(key.clone(), value);
        saved.push((key, previous));
    }
}

fn restore_fields(fields: &mut JsonMap, saved: SavedFields) {
    for (key, previous) in saved {
        if let Some(value) = previous {
            fields.insert(key, value);
        } else {
            fields.shift_remove(&key);
        }
    }
}
