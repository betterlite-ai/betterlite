use super::SkillsRouting;
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::routing::simple_shuffle::pick_matching;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::{
    access_windows::window::{ModelAccessWindow, is_window_active, reserved_message},
    retry_policy::eligibility::Availability,
    routing_groups::group::RoutingGroup,
};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
pub(super) struct Resolved<'route>(
    pub(super) usize,
    pub(super) &'route ChatDeployment,
    pub(super) String,
);
pub(super) fn resolve<'route>(
    routing: &'route SkillsRouting,
    model: &str,
    team: Option<&str>,
) -> Result<Resolved<'route>, MessagesCallError> {
    if !routing.model_names.contains(model)
        && let Some((index, deployment)) = deployment_id(routing, model)
    {
        let resolved_model = deployment.litellm_model.clone();
        let _allowed = filter_reserved(routing, &[index], team, &resolved_model)?;
        return Ok(Resolved(index, deployment, resolved_model));
    }
    let rewritten = rewritten_model(routing, model);
    if let Some(group) = routing.groups.callable_group(&rewritten) {
        let pooled = grouped(routing, group);
        if !pooled.is_empty() {
            let usable = filtered(routing, pooled, team, &rewritten)?;
            return pick(routing, prioritize(usable, group), &rewritten);
        }
        return resolve_name(routing, &rewritten, team);
    }
    if !routing.model_names.contains(&rewritten) {
        let pooled = pattern_pool(routing, &rewritten);
        if !pooled.is_empty() {
            let usable = filtered(routing, pooled, team, &rewritten)?;
            return pick(routing, usable, &rewritten);
        }
    }
    resolve_name(routing, &rewritten, team)
}
fn resolve_name<'route>(
    routing: &'route SkillsRouting,
    model: &str,
    team: Option<&str>,
) -> Result<Resolved<'route>, MessagesCallError> {
    let exact = matching_pool(routing, |deployment| deployment.model_group == model);
    let candidates = if exact.is_empty() {
        matching_pool(routing, |deployment| deployment.litellm_model == model)
    } else {
        exact
    };
    if candidates.is_empty() {
        return Err(no_deployments(model));
    }
    let filtered_pool = filtered(routing, candidates, team, model)?;
    pick(routing, filtered_pool, model)
}
fn filtered<'route>(
    routing: &SkillsRouting,
    pool: Vec<Resolved<'route>>,
    team: Option<&str>,
    model: &str,
) -> Result<Vec<Resolved<'route>>, MessagesCallError> {
    let indices: Vec<usize> = pool.iter().map(|item| item.0).collect();
    let allowed = filter_reserved(routing, &indices, team, model)?;
    Ok(pool
        .into_iter()
        .filter(|item| allowed.contains(&item.0))
        .collect())
}
fn pick<'route>(
    routing: &SkillsRouting,
    pool: Vec<Resolved<'route>>,
    model: &str,
) -> Result<Resolved<'route>, MessagesCallError> {
    let deployments: Vec<&ChatDeployment> = pool.iter().map(|item| item.1).collect();
    let subject = "the skills advisor";
    let chosen = pick_matching(&routing.executor, model, &deployments, subject)
        .map_err(|_error| no_deployments(model))?;
    let id = &chosen.model_id;
    let found = pool.into_iter().find(|item| item.1.model_id == *id);
    found.ok_or_else(|| no_deployments(model))
}
fn matching_pool<F>(routing: &SkillsRouting, include: F) -> Vec<Resolved<'_>>
where
    F: Fn(&ChatDeployment) -> bool,
{
    routing
        .executor
        .deployments
        .iter()
        .enumerate()
        .filter(|(_, deployment)| include(deployment))
        .map(|(index, deployment)| Resolved(index, deployment, deployment.litellm_model.clone()))
        .collect()
}
fn grouped<'route>(routing: &'route SkillsRouting, group: &RoutingGroup) -> Vec<Resolved<'route>> {
    group
        .models
        .iter()
        .flat_map(|member| matching_pool(routing, |deployment| deployment.model_group == *member))
        .collect()
}
fn pattern_pool<'route>(routing: &'route SkillsRouting, model: &str) -> Vec<Resolved<'route>> {
    let Some(found) = routing.patterns.route(model, None) else {
        return Vec::new();
    };
    found
        .into_iter()
        .filter_map(|candidate| {
            let id = candidate.model_id.as_deref()?;
            let (index, deployment) = deployment_id(routing, id)?;
            Some(Resolved(index, deployment, candidate.model))
        })
        .collect()
}
pub(super) fn deployment_id<'route>(
    routing: &'route SkillsRouting,
    model: &str,
) -> Option<(usize, &'route ChatDeployment)> {
    routing
        .executor
        .deployments
        .iter()
        .enumerate()
        .find(|(_, deployment)| deployment.model_id == model)
}
fn rewritten_model(routing: &SkillsRouting, model: &str) -> String {
    match routing.aliases.get(model) {
        Some(target) if !target.is_empty() => target.clone(),
        Some(_) | None => model.to_owned(),
    }
}
fn filter_reserved(
    routing: &SkillsRouting,
    indices: &[usize],
    team: Option<&str>,
    error_model: &str,
) -> Result<Vec<usize>, MessagesCallError> {
    let now = Utc::now();
    let mut allowed = Vec::new();
    let mut blocking: Option<&ModelAccessWindow> = None;
    for &index in indices {
        match blocking_window(routing, index, team, now) {
            None => allowed.push(index),
            Some(window) => blocking = blocking.or(Some(window)),
        }
    }
    if allowed.is_empty()
        && let Some(window) = blocking
    {
        return Err(bad_request(reserved_message(error_model, window)));
    }
    Ok(allowed)
}
fn blocking_window<'route>(
    routing: &'route SkillsRouting,
    index: usize,
    team: Option<&str>,
    now: DateTime<Utc>,
) -> Option<&'route ModelAccessWindow> {
    let Some(Some(windows)) = routing.windows.get(index) else {
        return None;
    };
    let mut first: Option<&ModelAccessWindow> = None;
    let mut permitted = false;
    for window in windows {
        if !matches!(is_window_active(window, now), Ok(true)) {
            continue;
        }
        if first.is_none() {
            first = Some(window);
        }
        if window.team_ids.iter().any(|id| Some(id.as_str()) == team) {
            permitted = true;
        }
    }
    if permitted { None } else { first }
}
pub(super) fn availability_of(routing: &SkillsRouting, model: &str) -> Availability {
    let count = deployment_count(routing, model);
    let fallbacks = &routing.fallbacks;
    let has_regular = !fallbacks.fallbacks.is_empty();
    let has_context = !fallbacks.context_window_fallbacks.is_empty();
    let has_policy = !fallbacks.content_policy_fallbacks.is_empty();
    Availability {
        healthy_deployments: count,
        all_deployments: count,
        context_window_fallbacks: has_context.then_some(count),
        content_policy_fallbacks: has_policy.then_some(count),
        regular_fallbacks: has_regular.then_some(count),
    }
}
fn deployment_count(routing: &SkillsRouting, model: &str) -> usize {
    if !routing.model_names.contains(model) && deployment_id(routing, model).is_some() {
        return 1;
    }
    let name = rewritten_model(routing, model);
    let matched = match routing.groups.callable_group(&name) {
        Some(group) => grouped(routing, group).len(),
        None if !routing.model_names.contains(&name) => pattern_pool(routing, &name).len(),
        None => 0_usize,
    };
    if matched > 0 {
        return matched;
    }
    let exact = matching_pool(routing, |deployment| deployment.model_group == name);
    if !exact.is_empty() {
        return exact.len();
    }
    matching_pool(routing, |deployment| deployment.litellm_model == name).len()
}
fn prioritize<'route>(
    mut pool: Vec<Resolved<'route>>,
    group: &RoutingGroup,
) -> Vec<Resolved<'route>> {
    let Some(priorities) = group.model_priorities.as_ref() else {
        return pool;
    };
    let floor = pool
        .iter()
        .filter_map(|item| priorities.get(&item.1.model_group))
        .min();
    let Some(min) = floor else { return pool };
    pool.retain(|item| priorities.get(&item.1.model_group) == Some(min));
    pool
}
fn no_deployments(model: &str) -> MessagesCallError {
    let message =
        format!("You passed in model={model}. There are no healthy deployments for this model");
    bad_request(message)
}
fn bad_request(message: String) -> MessagesCallError {
    let failure = CallFailure {
        status: Some(400_u16),
        message,
        error_type: Some(String::from("BadRequestError")),
        param: None,
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
    };
    MessagesCallError::Call(Box::new(failure))
}
