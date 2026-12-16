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
impl SkillsRouting {
    pub(super) fn resolve(
        &self,
        model: &str,
        team: Option<&str>,
    ) -> Result<Resolved<'_>, MessagesCallError> {
        if !self.model_names.contains(model)
            && let Some((index, deployment)) = self.deployment_id(model)
        {
            let resolved_model = deployment.litellm_model.clone();
            let _allowed = self.filter_reserved(&[index], team, &resolved_model)?;
            return Ok(Resolved(index, deployment, resolved_model));
        }
        let rewritten = self.rewritten(model);
        if let Some(group) = self.groups.callable_group(&rewritten) {
            let pooled = self.group_pool(group);
            if !pooled.is_empty() {
                let usable = self.filtered(pooled, team, &rewritten)?;
                return self.pick(prioritize(usable, group), &rewritten);
            }
        } else if !self.model_names.contains(&rewritten) {
            let pooled = self.pattern_pool(&rewritten);
            if !pooled.is_empty() {
                let usable = self.filtered(pooled, team, &rewritten)?;
                return self.pick(usable, &rewritten);
            }
        }
        self.resolve_name(&rewritten, team)
    }
    fn resolve_name(
        &self,
        model: &str,
        team: Option<&str>,
    ) -> Result<Resolved<'_>, MessagesCallError> {
        let exact = self.pool(|deployment| deployment.model_group == model);
        let pool = if exact.is_empty() {
            self.pool(|deployment| deployment.litellm_model == model)
        } else {
            exact
        };
        if pool.is_empty() {
            return Err(no_deployments(model));
        }
        let filtered_pool = self.filtered(pool, team, model)?;
        self.pick(filtered_pool, model)
    }
    fn filtered<'route>(
        &self,
        pool: Vec<Resolved<'route>>,
        team: Option<&str>,
        model: &str,
    ) -> Result<Vec<Resolved<'route>>, MessagesCallError> {
        let indices: Vec<usize> = pool.iter().map(|item| item.0).collect();
        let allowed = self.filter_reserved(&indices, team, model)?;
        Ok(pool
            .into_iter()
            .filter(|item| allowed.contains(&item.0))
            .collect())
    }
    fn pick<'route>(
        &self,
        pool: Vec<Resolved<'route>>,
        model: &str,
    ) -> Result<Resolved<'route>, MessagesCallError> {
        let deployments: Vec<&ChatDeployment> = pool.iter().map(|item| item.1).collect();
        let subject = "the skills advisor";
        let chosen = pick_matching(&self.executor, model, &deployments, subject);
        let chosen = chosen.map_err(|_| no_deployments(model))?;
        let id = &chosen.model_id;
        let found = pool.into_iter().find(|item| item.1.model_id == *id);
        found.ok_or_else(|| no_deployments(model))
    }
    fn pool<'route, F>(&'route self, include: F) -> Vec<Resolved<'route>>
    where
        F: Fn(&ChatDeployment) -> bool,
    {
        self.executor
            .deployments
            .iter()
            .enumerate()
            .filter(|(_, deployment)| include(deployment))
            .map(|(index, deployment)| {
                Resolved(index, deployment, deployment.litellm_model.clone())
            })
            .collect()
    }
    fn group_pool<'route>(&'route self, group: &RoutingGroup) -> Vec<Resolved<'route>> {
        group
            .models
            .iter()
            .flat_map(|member| self.pool(|deployment| deployment.model_group == *member))
            .collect()
    }
    fn pattern_pool<'route>(&'route self, model: &str) -> Vec<Resolved<'route>> {
        let Some(found) = self.patterns.route(model, None) else {
            return Vec::new();
        };
        found
            .into_iter()
            .filter_map(|candidate| {
                let id = candidate.model_id.as_deref()?;
                let (index, deployment) = self.deployment_id(id)?;
                Some(Resolved(index, deployment, candidate.model))
            })
            .collect()
    }
    pub(super) fn deployment_id(&self, model: &str) -> Option<(usize, &ChatDeployment)> {
        self.executor
            .deployments
            .iter()
            .enumerate()
            .find(|(_, deployment)| deployment.model_id == model)
    }
    fn rewritten(&self, model: &str) -> String {
        match self.aliases.get(model) {
            Some(target) if !target.is_empty() => target.clone(),
            Some(_) | None => model.to_owned(),
        }
    }
    fn filter_reserved(
        &self,
        indices: &[usize],
        team: Option<&str>,
        error_model: &str,
    ) -> Result<Vec<usize>, MessagesCallError> {
        let now = Utc::now();
        let mut allowed = Vec::new();
        let mut blocking: Option<&ModelAccessWindow> = None;
        for &index in indices {
            match self.blocking_window(index, team, now) {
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
    fn blocking_window(
        &self,
        index: usize,
        team: Option<&str>,
        now: DateTime<Utc>,
    ) -> Option<&ModelAccessWindow> {
        let Some(Some(windows)) = self.windows.get(index) else {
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
    pub(super) fn availability(&self, model: &str) -> Availability {
        let count = self.deployment_count(model);
        let fallbacks = &self.fallbacks;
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
    fn deployment_count(&self, model: &str) -> usize {
        if !self.model_names.contains(model) && self.deployment_id(model).is_some() {
            return 1;
        }
        let rewritten = self.rewritten(model);
        if let Some(group) = self.groups.callable_group(&rewritten) {
            let grouped = self.group_pool(group).len();
            if grouped > 0 {
                return grouped;
            }
        } else if !self.model_names.contains(&rewritten) {
            let patterned = self.pattern_pool(&rewritten).len();
            if patterned > 0 {
                return patterned;
            }
        }
        let exact = self.pool(|deployment| deployment.model_group == rewritten);
        if !exact.is_empty() {
            return exact.len();
        }
        self.pool(|deployment| deployment.litellm_model == rewritten)
            .len()
    }
}
fn prioritize<'route>(
    mut pool: Vec<Resolved<'route>>,
    group: &RoutingGroup,
) -> Vec<Resolved<'route>> {
    let Some(priorities) = group.model_priorities.as_ref() else {
        return pool;
    };
    let min = pool
        .iter()
        .filter_map(|item| priorities.get(&item.1.model_group))
        .min();
    let Some(min) = min else { return pool };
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
