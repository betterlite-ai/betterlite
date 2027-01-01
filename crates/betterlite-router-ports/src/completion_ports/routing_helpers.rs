use betterlite_auth::model_grant_intersection::token::GrantToken;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::model_group_usage::access_filter::{
    AccessFilterRequest, KeyGrants, filter_by_access_groups,
};
use chrono::{DateTime, Utc};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::router_weights::{Group, Weights};
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_catalog::types::CandidateView;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::model_catalog_lookup::listing::get_all_deployments;
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::routing_groups::priority::prioritized;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::static_eligibility::tokens::{
    TokenLimits, TokenPayload, count_for_pre_call_checks,
};
use betterlite_router::strategy_dispatch::groups::RoutingGroups;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::{RouterError, Selection};

use super::errors::{integer, list, text};
use super::routing::RoutingConfig;
use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::router::ProxyRouter;

// the request field the proxy's pre-call step writes the key's or team's validated router weights into
const ROUTER_WEIGHTS: &str = "_router_weights";

pub(super) type SelectionClock = dyn Fn() -> DateTime<Utc> + Send + Sync;

// Tags, access grants and reservations all follow the group after alias and fallback resolution.
pub(super) struct TagGroup<'router> {
    pub(super) name: Cell<String>,
    pub(super) grants: Option<&'router KeyGrants>,
    pub(super) now: DateTime<Utc>,
}

pub(super) struct RoutingView<'router> {
    pub(super) tag_group: Option<TagGroup<'router>>,
    pub(super) indexes: &'router RouterIndexes,
    pub(super) router: &'router ProxyRouter,
    pub(super) snapshot: &'router DeploymentCatalog,
}

impl CandidateView for RoutingView<'_> {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        // The resolver has applied aliases here. A callable group keeps its own name for tag policy.
        if let Some(policy) = &self.tag_group {
            policy.name.set(model.to_owned());
        }
        let group = self.indexes.routing_groups.callable_group(model)?;
        let members = group.models.iter();
        let rows =
            members.flat_map(|member| get_all_deployments(self.snapshot, member, None, team_id));
        Some(
            rows.map(|deployment| prioritized(group, &deployment))
                .collect(),
        )
    }

    fn filter_access_groups(
        &self,
        model: &str,
        deployments: Vec<DeploymentSpec>,
        team_id: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        let Some(key) = self.tag_group.as_ref().and_then(|group| group.grants) else {
            return deployments;
        };
        let queries = self.router.catalog_queries(self.snapshot, self.indexes);
        let filter = AccessFilterRequest {
            team_id,
            metadata: Some(key),
            litellm_metadata: None,
            model,
            deployments: &deployments,
        };
        filter_by_access_groups(&filter, queries.access_groups, &queries.lookup)
            .inspect_err(|error| tracing::warn!(%error, "deployment access group lookup failed"))
            .unwrap_or_default()
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        team_id: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        let Some(group) = &self.tag_group else {
            return Ok(deployments);
        };
        let resolved = group.name.take();
        let model = resolved.as_str();
        // Direct ID resolution skips the group filter and names the backend in its refusal.
        let name = match deployments.as_slice() {
            [row] if row.id() == Some(model) && !self.snapshot.model_names.contains(model) => {
                litellm_model(row)
            }
            _ => model,
        };
        let zones = &self.router.timezones;
        let filtered = reserved_deployments(name, &deployments, team_id, group.now, zones);
        group.name.set(resolved);
        filtered
    }

    fn default_fallback(&self) -> Option<String> {
        let first = first_default_fallback(&self.router.settings.fallbacks)?;
        let fallback = target_model_group(first);
        if let Some(policy) = &self.tag_group {
            policy.name.set(fallback.to_owned());
        }
        Some(fallback.to_owned())
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.router.inferred)(model)
    }
}

pub(super) fn caller_grants(selection: &Selection<'_>) -> Option<KeyGrants> {
    let token = GrantToken::of(selection.4?);
    Some(KeyGrants {
        models: token.models,
        team_models: token.team_models,
    })
}

pub(super) fn group_deployments(snapshot: &DeploymentCatalog, model: &str) -> Vec<DeploymentSpec> {
    snapshot
        .name_index
        .get(model)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| snapshot.models.get(*row).cloned())
                .collect()
        })
        .unwrap_or_default()
}

// count_for_pre_call_checks over the tool-call view of the caller the selection carries.
pub(super) async fn pre_call_tokens(
    config: &RoutingConfig,
    snapshot: &DeploymentCatalog,
    selection: &Selection<'_>,
    facts: &RequestFacts,
) -> Option<usize> {
    let deployments = group_deployments(snapshot, selection.0);
    let tool_calls = config.tool_calls.view(selection.4);
    let payload = TokenPayload {
        messages: facts.messages.as_deref(),
        input: facts.input.as_ref(),
        instructions: facts.instructions.as_deref(),
        system: facts.system.as_ref(),
        tools: &facts.tools,
        tool_calls: tool_calls.as_ref(),
    };
    let limits: &(dyn TokenLimits + Sync) = config.limits.as_ref();
    let tokens = config.tokens.as_ref();
    count_for_pre_call_checks(selection.0, &deployments, &payload, limits, tokens).await
}

// _replace_routing_groups over the router's index; every alias and model name shadows a same-named group
pub(super) fn routing_scope(
    indexes: &RouterIndexes,
    snapshot: &DeploymentCatalog,
    dispatch: &mut StrategyDispatch,
    aliases: &BTreeMap<String, String>,
) -> Result<(RoutingGroups, BTreeSet<String>), RouterError> {
    // routing_strategy_args are not decoded per group yet, so each group selector runs on its strategy's defaults
    let groups = indexes
        .routing_groups
        .dispatch_groups(dispatch, &|_group| None)
        .map_err(|error| RouterError::from(error.to_string()))?;
    let names = aliases.keys().chain(snapshot.name_index.keys());
    Ok((groups, names.cloned().collect()))
}

// the attempted_targets the walk stamped, plus the group this hop runs, which LiteLLM records before the call
pub(super) fn stamped_attempts(request: &RequestMap, model: &str) -> Option<AttemptedTargets> {
    let Some(Json::List(entries)) = request.get(ATTEMPTED_TARGETS) else {
        return None;
    };
    let mut attempted = AttemptedTargets::default();
    for entry in entries {
        if let Json::Text(key) = entry {
            attempted.keys.insert(key.clone());
        }
    }
    attempted.keys.insert(model.to_owned());
    Some(attempted)
}

pub(super) fn facts_for(selection: &Selection<'_>, input: Option<&Json>) -> RequestFacts {
    let request = selection.3;
    let messages = if let Json::List(items) = selection.1 {
        Some(items.clone())
    } else {
        None
    };
    RequestFacts {
        messages,
        input: input.filter(|value| !matches!(value, Json::Null)).cloned(),
        instructions: text(request, "instructions").map(str::to_owned),
        system: request.get("system").cloned(),
        tools: list(request, "tools"),
        response_format: request.contains_key("response_format"),
        allowed_model_region: text(request, "allowed_model_region").map(str::to_owned),
        target_order: request.get("_target_order").and_then(integer),
        input_token_count: None,
        compaction_pending: selection.5.is_some_and(|handle| handle.pending(request)),
    }
}

pub(super) fn skipped_ids(request: &RequestMap, key: &str) -> Vec<String> {
    if let Some(Json::List(items)) = request.get(key) {
        items
            .iter()
            .filter_map(|item| {
                if let Json::Text(id) = item {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect()
    } else {
        Vec::new()
    }
}

pub(super) fn first_choice(response: &Json) -> (bool, Option<&str>) {
    let Json::Object(fields) = response else {
        return (false, None);
    };
    let Some(Json::List(choices)) = fields.get("choices") else {
        return (false, None);
    };
    let Some(first) = choices.first() else {
        return (false, None);
    };
    let Json::Object(entry) = first else {
        return (true, None);
    };
    (true, text(entry, "finish_reason"))
}

// _scoped_weights: the request's weights for the group model_group_alias resolves the requested name to
pub(super) fn scoped_weights(indexes: &RouterIndexes, selection: &Selection<'_>) -> Option<Group> {
    let stored = selection
        .3
        .get(ROUTER_WEIGHTS)
        .filter(|value| **value != Json::Null)?;
    // the pre-call step validated and re-encoded the weights, so a value that does not decode never came from it
    let mut weights = serde_json::to_value(stored)
        .and_then(serde_json::from_value::<Weights>)
        .inspect_err(|error| tracing::warn!(%error, "ignoring undecodable _router_weights"))
        .ok()?;
    let group = indexes
        .aliases
        .get(selection.0)
        .and_then(AliasTarget::resolved)
        .unwrap_or(selection.0);
    weights.remove(group)
}
