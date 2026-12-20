use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::types::{CandidateView, CatalogLookupError};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::{
    FallbackChain, FallbackTarget as PolicyTarget,
};
use betterlite_router::fallback_plans::groups::fallback_lookup_groups;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::static_eligibility::tokens::{
    TokenLimits, TokenPayload, count_for_pre_call_checks,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::Selection;

use super::errors::{RETRY_SKIPPED, integer, list, text};
use super::routing::RoutingConfig;
use crate::proxy_router::router::ProxyRouter;

pub(super) enum ChainState {
    Absent,
    Unresolved,
    Resolved(Vec<PolicyTarget>),
}

pub(super) struct RoutingView<'router> {
    pub(super) router: &'router ProxyRouter,
}

impl CandidateView for RoutingView<'_> {
    fn routing_group(&self, _model: &str, _team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        None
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
        None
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

pub(super) fn resolved_aliases(aliases: &AliasMap) -> BTreeMap<String, String> {
    aliases
        .iter()
        .filter_map(|(name, target)| {
            target
                .resolved()
                .map(|resolved| (name.clone(), resolved.to_owned()))
        })
        .collect()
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

pub(super) fn chain_state(model: &str, request: &RequestMap, configured: &Json) -> ChainState {
    let selected = match request.get("content_policy_fallbacks") {
        Some(value) => value.clone(),
        None => configured.clone(),
    };
    if matches!(selected, Json::Null) {
        return ChainState::Absent;
    }
    let metadata = request_metadata(request);
    let groups = fallback_lookup_groups(&metadata, Some(model));
    let mut found = Vec::new();
    for group in groups {
        found = chain_models(&selected, group);
        if !found.is_empty() {
            break;
        }
    }
    if found.is_empty() {
        return ChainState::Unresolved;
    }
    let targets = found
        .into_iter()
        .map(|model| PolicyTarget {
            model,
            target_order: None,
            excluded_deployment_ids: Vec::new(),
        })
        .collect();
    ChainState::Resolved(targets)
}

pub(super) fn fallback_chain(state: &ChainState) -> FallbackChain<'_> {
    match state {
        ChainState::Absent => FallbackChain::Absent,
        ChainState::Unresolved => FallbackChain::Unresolved,
        ChainState::Resolved(targets) => FallbackChain::Resolved {
            targets: targets.as_slice(),
            has_unattempted: true,
        },
    }
}

fn push_target(value: &Json, out: &mut Vec<String>) {
    match value {
        Json::Text(model) => out.push(model.clone()),
        Json::Object(fields) => {
            if let Some(Json::Text(model)) = fields.get("model") {
                out.push(model.clone());
            }
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => {}
    }
}

fn push_targets(value: &Json, out: &mut Vec<String>) {
    if let Json::List(items) = value {
        for item in items {
            push_target(item, out);
        }
    } else {
        push_target(value, out);
    }
}

fn push_group(entries: &JsonObject, group: &str, out: &mut Vec<String>) {
    if let Some(value) = entries.get(group) {
        push_targets(value, out);
    }
    if group != "*"
        && let Some(value) = entries.get("*")
    {
        push_targets(value, out);
    }
}

fn chain_models(chain: &Json, group: &str) -> Vec<String> {
    let mut out = Vec::new();
    match chain {
        Json::Null => {}
        Json::Object(entries) => push_group(entries, group, &mut out),
        Json::List(entries) => {
            for entry in entries {
                match entry {
                    Json::Object(fields) if matches!(fields.get("model"), Some(Json::Text(_))) => {
                        push_target(entry, &mut out);
                    }
                    Json::Object(fields) => push_group(fields, group, &mut out),
                    Json::Null
                    | Json::Bool(_)
                    | Json::Number(_)
                    | Json::Text(_)
                    | Json::List(_) => {
                        push_target(entry, &mut out);
                    }
                }
            }
        }
        Json::Bool(_) | Json::Number(_) | Json::Text(_) => push_target(chain, &mut out),
    }
    out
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
