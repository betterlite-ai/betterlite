use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::fallback_plans;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::fallback_categories::contracts::{
    FallbackChain, FallbackTarget as PolicyTarget, OrdinaryFallbacks, RefusalRequest,
    RefusalResponse,
};
use betterlite_router::fallback_categories::gates::raises_anthropic_refusal;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request,
};
use betterlite_router::fallback_plans::plan::resolve_chain;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;

use super::support::enabled_flag;

pub(super) struct ProviderTables {
    catalog: Arc<ModelCatalog>,
    registry: JSONProviderRegistry,
    known: BTreeSet<String>,
    custom: BTreeSet<String>,
    environment: BTreeMap<String, String>,
}

impl ProviderTables {
    pub(super) fn build(snapshot: &DeploymentCatalog) -> Self {
        Self {
            catalog: BundledCatalog::default().get(),
            registry: JSONProviderRegistry::load(),
            known: snapshot.name_index.keys().cloned().collect(),
            custom: BTreeSet::default(),
            environment: BTreeMap::default(),
        }
    }

    pub(super) fn provider_names(&self) -> ProviderNames<'_> {
        ProviderNames {
            catalog: self.catalog.as_ref(),
            known_model_names: &self.known,
            custom_providers: &self.custom,
            environment: &self.environment,
            registry: &self.registry,
        }
    }
}

pub(super) fn decode_chain(value: &Json) -> Vec<FallbackChainEntry> {
    let Ok(wire) = serde_json::to_string(value) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<FallbackChainEntry>>(&wire).unwrap_or_default()
}

pub(super) fn override_chain(request: &RequestMap, key: &str) -> Option<Vec<FallbackChainEntry>> {
    match request.get(key) {
        None => None,
        Some(Json::Null) => Some(Vec::new()),
        Some(value) => Some(decode_chain(value)),
    }
}

pub(super) fn refusal_chain(
    request: &RequestMap,
    key: &str,
    configured: &[FallbackChainEntry],
) -> Option<Vec<FallbackChainEntry>> {
    let Some(value) = request.get(key) else {
        if configured.is_empty() {
            return None;
        }
        return Some(configured.to_vec());
    };
    if matches!(value, Json::Null) {
        return None;
    }
    Some(decode_chain(value))
}

pub(super) fn attempted_from(request: &RequestMap, model: &str) -> Option<AttemptedTargets> {
    let Some(Json::List(entries)) = request.get(ATTEMPTED_TARGETS) else {
        return None;
    };
    let mut keys = BTreeSet::new();
    for entry in entries {
        if let Json::Text(key) = entry {
            keys.insert(key.clone());
        }
    }
    keys.insert(model.to_owned());
    Some(AttemptedTargets { keys })
}

pub(super) enum ChainView {
    Absent,
    Unresolved,
    Resolved {
        targets: Vec<PolicyTarget>,
        has_unattempted: bool,
    },
}

impl ChainView {
    pub(super) fn as_chain(&self) -> FallbackChain<'_> {
        match self {
            Self::Absent => FallbackChain::Absent,
            Self::Unresolved => FallbackChain::Unresolved,
            Self::Resolved {
                targets,
                has_unattempted,
            } => FallbackChain::Resolved {
                targets,
                has_unattempted: *has_unattempted,
            },
        }
    }
}

pub(super) fn resolve_view(
    entries: Option<&[FallbackChainEntry]>,
    lookup: &[&str],
    names: &ProviderNames<'_>,
    attempted: Option<&AttemptedTargets>,
) -> ChainView {
    let Some(chain) = entries else {
        return ChainView::Absent;
    };
    let empty = AttemptedTargets::default();
    let keys = attempted.unwrap_or(&empty);
    let Some(found) = resolve_chain(chain, lookup, names, keys) else {
        return ChainView::Unresolved;
    };
    let targets = found
        .targets
        .iter()
        .map(|target| PolicyTarget {
            model: target_model_group(target).to_owned(),
            target_order: None,
            excluded_deployment_ids: Vec::new(),
        })
        .collect();
    let has_unattempted = attempted.is_none() || found.has_unattempted;
    ChainView::Resolved {
        targets,
        has_unattempted,
    }
}

pub(super) fn refusal_available(
    request: &RequestMap,
    model: &str,
    settings: &fallback_plans::Settings,
    names: &ProviderNames<'_>,
    response: RefusalResponse,
    function_name: &str,
) -> bool {
    let metadata = request_metadata(request);
    let disabled =
        fallbacks_disabled_for_request(&metadata, enabled_flag(request, "disable_fallbacks"));
    let content = refusal_chain(
        request,
        "content_policy_fallbacks",
        &settings.content_policy_fallbacks,
    );
    let ordinary_entries = refusal_chain(request, "fallbacks", &settings.fallbacks);
    let lookup = fallback_lookup_groups(&metadata, Some(model));
    let attempted = attempted_from(request, model);
    let content_view = resolve_view(content.as_deref(), &lookup, names, attempted.as_ref());
    let ordinary_view = resolve_view(
        ordinary_entries.as_deref(),
        &lookup,
        names,
        attempted.as_ref(),
    );
    let ordinary = if ordinary_entries.is_none() {
        OrdinaryFallbacks::Absent
    } else {
        OrdinaryFallbacks::Standard(ordinary_view.as_chain())
    };
    let mut groups: Vec<String> = Vec::new();
    for entry in &settings.fallbacks {
        if let FallbackChainEntry::Group(group) = entry {
            for name in group.keys() {
                groups.push(name.clone());
            }
        }
    }
    let group_refs: Vec<&str> = groups.iter().map(String::as_str).collect();
    let gate = RefusalRequest {
        fallbacks_disabled: disabled,
        content_policy: content_view.as_chain(),
        ordinary: &ordinary,
        router_fallbacks: &group_refs,
    };
    raises_anthropic_refusal(function_name, response, &gate)
}

pub(super) fn chain_json(entries: &[FallbackChainEntry]) -> Json {
    if entries.is_empty() {
        return Json::Null;
    }
    let Ok(wire) = serde_json::to_string(entries) else {
        return Json::Null;
    };
    serde_json::from_str::<Json>(&wire).unwrap_or(Json::Null)
}
