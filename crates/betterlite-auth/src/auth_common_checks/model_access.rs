use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ModelAccessObject;
use betterlite_models::decisions::Json;

use crate::agent::AgentRef;
use crate::agent::get_agent_by_id;
use crate::agent_policy::AgentResponse;
use crate::agent_policy::admission::managed_agent_policy;
use crate::auth_model_grants::caller::{CallerChecks, check_agent_caller};
use crate::auth_model_grants::ceiling::check_agent_ceiling;
use crate::auth_model_patterns::decision::{ModelAccessContext, can_object_call_model};
use crate::auth_model_patterns::grant::{ModelGrantPattern, resolve_team_alias};
use crate::auth_model_patterns::user_model::can_user_call_model;
use crate::auth_pricing::project::{
    DeploymentProjectGrant, ProjectCollaborators, run_project_checks,
};
use crate::auth_request_models::RequestedModels;
use crate::auth_request_models::is_falsey;
use crate::auth_tenant_budgets::TenantAdmission;
use crate::entity_model_access::error::EntityModelAccessError;
use crate::model_grant_intersection::stamp::{StampRequest, stamp_matched_groups};
use crate::team_budget_admission::sources::Membership;

use super::context::{Collaborators, RequestState, key_aliases, names_model, team_aliases};
use super::denial::{no_model_grants_exception, trace_id_exception};
use super::error::CommonChecksError;
use super::pre::Preloaded;

// the per-model, per-agent and project checks, then the group attribution the gathered budgets read
pub async fn run(
    request: &mut RequestState<'_>,
    deps: &Collaborators<'_>,
    pre: &Preloaded,
) -> Result<Vec<String>, CommonChecksError> {
    require_agent_trace(request, deps)?;
    check_managed_agent(request, deps, &pre.model)?;
    check_agent_limits(request, deps, &pre.model).await?;
    check_personal_user(request, deps, pre)?;
    check_project(request, deps, pre).await?;
    Ok(stamp(request, deps, pre).await)
}

fn require_agent_trace(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
) -> Result<(), CommonChecksError> {
    let Some(agent_id) = request
        .token
        .as_deref()
        .and_then(|token| token.view.token.agent_id.as_deref())
        .filter(|agent_id| !agent_id.is_empty())
    else {
        return Ok(());
    };
    let Some(agent) = get_agent_by_id(deps.registry, agent_id) else {
        return Ok(());
    };
    if !requires_trace(&agent) {
        return Ok(());
    }
    let chain_id = deps.trace.chain_id(request.trace_headers);
    if chain_id.is_some_and(|value| !value.is_empty()) {
        return Ok(());
    }
    Err(CommonChecksError::Proxy(Box::new(trace_id_exception())))
}

// (agent.litellm_params or {}).get("require_trace_id_on_calls_by_agent") truthiness
fn requires_trace(agent: &AgentRef) -> bool {
    agent
        .litellm_params
        .get("require_trace_id_on_calls_by_agent")
        .and_then(|raw| serde_json::from_str::<Json>(raw.get()).ok())
        .is_some_and(|value| !is_falsey(&value))
}

// the managed record must grant at least one model list before B747's grant check runs
fn check_managed_agent(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    model: &RequestedModels,
) -> Result<(), CommonChecksError> {
    if !names_model(model) {
        return Ok(());
    }
    let Some(token) = request.token.as_deref() else {
        return Ok(());
    };
    let Some(policy) = managed_agent_policy(Some(token)) else {
        return Ok(());
    };
    let Some(granted) = managed_models(policy) else {
        return Err(CommonChecksError::Proxy(Box::new(
            no_model_grants_exception(),
        )));
    };
    let aliases = team_aliases(Some(token));
    let resolved = resolve_team_alias(
        model,
        &aliases,
        token.view.token.team_id.as_deref(),
        deps.models.view,
    );
    let grant = ModelGrantPattern {
        models: granted,
        team_model_aliases: BTreeMap::new(),
        key_model_aliases: key_aliases(Some(token)),
        team_id: token.view.token.team_id.clone(),
    };
    EntityModelAccessError::gate(can_object_call_model(
        &resolved,
        &grant,
        ModelAccessObject::Agent,
        deps.models,
        0,
    ))
    .map_err(|error| CommonChecksError::entity_model(error))
}

// (managed_policy.object_permission or {}).get("models", ()): only a nonempty list of names is a grant
fn managed_models(policy: &AgentResponse) -> Option<Vec<String>> {
    let permission = policy.object_permission.as_ref()?;
    let raw = permission.get("models")?;
    let Json::List(items) = serde_json::from_str::<Json>(raw.get()).ok()? else {
        return None;
    };
    let models: Vec<String> = items
        .iter()
        .filter_map(|item| match item {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect();
    // a list that carries no name grants nothing, the same refusal as a missing list
    (!models.is_empty()).then_some(models)
}

// _check_agent_access_group_model_access then _check_agent_caller_model_access
async fn check_agent_limits(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    model: &RequestedModels,
) -> Result<(), CommonChecksError> {
    let token = request.token.as_deref();
    check_agent_ceiling(model, token, deps.agent_access, deps.models)
        .await
        .map_err(|error| CommonChecksError::agent_grants(error))?;
    let checks = CallerChecks {
        teams: deps.team_lookup,
        admission: deps.teams,
        context: deps.models,
    };
    check_agent_caller(model, token, deps.agent_access, &checks)
        .await
        .map_err(|error| CommonChecksError::agent_grants(error))
}

// can_user_call_model runs only for a personal key: no team and a loaded user row
fn check_personal_user(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    pre: &Preloaded,
) -> Result<(), CommonChecksError> {
    if !names_model(&pre.model) {
        return Ok(());
    }
    let (Some(user), None) = (request.user, request.team) else {
        return Ok(());
    };
    let decision = can_user_call_model(&pre.model, Some(user), &pre.key_aliases, deps.models);
    EntityModelAccessError::gate(decision).map_err(CommonChecksError::entity_model)
}

// _run_project_checks: blocked, the project grant, then its budgets unless they are skipped
async fn check_project(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    pre: &Preloaded,
) -> Result<(), CommonChecksError> {
    let context = ModelAccessContext {
        view: deps.models.view,
        global_model_aliases: deps.models.global_model_aliases,
        compaction: deps.models.compaction,
        provider: deps.models.provider,
        max_recurse_depth: deps.models.max_recurse_depth,
    };
    let grant = DeploymentProjectGrant { context };
    let admission = TenantAdmission {
        reader: deps.tenant.reader,
        alerts: deps.tenant.alerts,
    };
    let collaborators = ProjectCollaborators {
        grant: &grant,
        admission,
    };
    run_project_checks(
        request.project,
        &pre.model,
        pre.skip_all,
        request.token.as_deref(),
        &collaborators,
    )
    .await
    .map_err(|error| CommonChecksError::project(error))
}

// stamp_matched_model_access_groups: best effort, and only a token can receive the stamp
async fn stamp(
    request: &mut RequestState<'_>,
    deps: &Collaborators<'_>,
    pre: &Preloaded,
) -> Vec<String> {
    let models: Option<&[String]> = match &pre.model {
        RequestedModels::None => None,
        RequestedModels::One(name) => Some(std::slice::from_ref(name)),
        RequestedModels::Many(names) => Some(names.as_slice()),
    };
    let membership = match &pre.membership {
        Membership::Unloaded => None,
        Membership::Loaded(row) => row.as_deref().cloned(),
    };
    let stamp_request = StampRequest {
        models,
        auth: request.token.as_deref_mut(),
        team: request.team_cached,
        project: request.project,
        membership,
        membership_loaded: pre.membership_loaded,
        groups: deps.serving,
        sources: deps.grants,
    };
    stamp_matched_groups(stamp_request).await
}
