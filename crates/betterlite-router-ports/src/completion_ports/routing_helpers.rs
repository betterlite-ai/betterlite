use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::types::CandidateView;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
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

use super::errors::{RETRY_SKIPPED, integer, list, text};
use super::routing::RoutingConfig;
use crate::proxy_router::router::ProxyRouter;

pub(super) struct RoutingView<'router> {
    pub(super) router: &'router ProxyRouter,
    pub(super) snapshot: &'router DeploymentCatalog,
}

impl CandidateView for RoutingView<'_> {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        let group = self.router.routing_groups.callable_group(model)?;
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
        _model: &str,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        deployments
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        Ok(deployments)
    }

    fn default_fallback(&self) -> Option<String> {
        let first = first_default_fallback(&self.router.settings.fallbacks)?;
        Some(target_model_group(first).to_owned())
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.router.inferred)(model)
    }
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
    router: &ProxyRouter,
    snapshot: &DeploymentCatalog,
    dispatch: &mut StrategyDispatch,
    aliases: &BTreeMap<String, String>,
) -> Result<(RoutingGroups, BTreeSet<String>), RouterError> {
    // routing_strategy_args are not decoded per group yet, so each group selector runs on its strategy's defaults
    let groups = router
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

pub(super) fn facts_for(selection: &Selection<'_>, request: &RequestMap) -> RequestFacts {
    let messages = if let Json::List(items) = selection.1 {
        Some(items.clone())
    } else {
        None
    };
    RequestFacts {
        messages,
        input: request.get("input").cloned(),
        instructions: text(request, "instructions").map(str::to_owned),
        system: request.get("system").cloned(),
        tools: list(request, "tools"),
        response_format: request.contains_key("response_format"),
        target_order: request.get("_target_order").and_then(integer),
        input_token_count: None,
        compaction_pending: false,
    }
}

pub(super) fn skipped_ids(request: &RequestMap) -> Vec<String> {
    if let Some(Json::List(items)) = request.get(RETRY_SKIPPED) {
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
    let choices = if let Json::Object(fields) = response {
        if let Some(Json::List(items)) = fields.get("choices") {
            Some(items)
        } else {
            None
        }
    } else {
        None
    };
    let Some(choices) = choices else {
        return (false, None);
    };
    let reason = choices.first().and_then(|choice| {
        if let Json::Object(entry) = choice {
            if let Some(Json::Text(reason)) = entry.get("finish_reason") {
                Some(reason.as_str())
            } else {
                None
            }
        } else {
            None
        }
    });
    (!choices.is_empty(), reason)
}
