use crate::proxy_router::router::ProxyRouter;
use betterlite_config::sections::fallback_plans::{self, chains::FallbackChainEntry};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogSnapshot as LookupSnapshot;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::{
    FallbackChain, OrdinaryFallbacks, RefusalRequest, RefusalResponse,
};
use betterlite_router::fallback_categories::gates::raises_anthropic_refusal;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request,
};
use betterlite_router::fallback_plans::plan::resolve_chain;
use betterlite_sdk::{call_setup::RequestMap, router_completion::ATTEMPTED_TARGETS};
use std::collections::BTreeSet;
pub(super) struct ProviderTables<'router> {
    resolution: ResolutionContext<'router>,
}
impl<'router> ProviderTables<'router> {
    // the provider names of the map the caller loaded, so every check in one call reads the same one
    pub(super) fn new(router: &'router ProxyRouter, loaded: &'router LookupSnapshot) -> Self {
        Self {
            resolution: router.lookup.resolution(loaded),
        }
    }
    pub(super) const fn provider_names(&self) -> ProviderNames<'_> {
        ProviderNames {
            catalog: self.resolution.catalog,
            known_model_names: self.resolution.known_model_names,
            custom_providers: self.resolution.custom_providers,
            environment: self.resolution.environment,
            registry: &self.resolution.registry,
        }
    }
}
pub(super) struct RefusalCall<'call>(pub(super) &'call str, pub(super) RefusalResponse);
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
    match request.get(key) {
        None => (!configured.is_empty()).then_some(configured.to_vec()),
        Some(Json::Null) => None,
        Some(value) => Some(decode_chain(value)),
    }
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
fn chain_of<'plan>(
    entries: Option<&'plan [FallbackChainEntry]>,
    lookup: &[&str],
    names: &ProviderNames<'_>,
    attempted: Option<&AttemptedTargets>,
) -> FallbackChain<'plan> {
    let Some(chain) = entries else {
        return FallbackChain::Absent;
    };
    let empty = AttemptedTargets::default();
    match resolve_chain(chain, lookup, names, attempted.unwrap_or(&empty)) {
        Some(found) => FallbackChain::Resolved {
            targets: &[],
            has_unattempted: attempted.is_none() || found.has_unattempted,
        },
        None => FallbackChain::Unresolved,
    }
}
fn fallback_group_names(entries: &[FallbackChainEntry]) -> Vec<&str> {
    let mut groups = Vec::new();
    for entry in entries {
        if let FallbackChainEntry::Group(group) = entry {
            groups.extend(group.keys().map(String::as_str));
        }
    }
    groups
}
pub(super) fn refusal_available(
    request: &RequestMap,
    model: &str,
    settings: &fallback_plans::Settings,
    names: &ProviderNames<'_>,
    call: &RefusalCall<'_>,
) -> bool {
    let metadata = request_metadata(request);
    let disabled = fallbacks_disabled_for_request(
        &metadata,
        matches!(request.get("disable_fallbacks"), Some(Json::Bool(true))),
    );
    let content = refusal_chain(
        request,
        "content_policy_fallbacks",
        &settings.content_policy_fallbacks,
    );
    let ordinary_entries = refusal_chain(request, "fallbacks", &settings.fallbacks);
    let lookup = fallback_lookup_groups(&metadata, Some(model));
    let attempted = attempted_from(request, model);
    let content_policy = chain_of(content.as_deref(), &lookup, names, attempted.as_ref());
    let ordinary = ordinary_entries
        .as_deref()
        .map_or(OrdinaryFallbacks::Absent, |chain| {
            OrdinaryFallbacks::Standard(chain_of(Some(chain), &lookup, names, attempted.as_ref()))
        });
    let groups = fallback_group_names(&settings.fallbacks);
    let gate = RefusalRequest {
        fallbacks_disabled: disabled,
        content_policy,
        ordinary: &ordinary,
        router_fallbacks: &groups,
    };
    raises_anthropic_refusal(call.0, call.1, &gate)
}
pub(crate) fn chain_json(entries: &[FallbackChainEntry]) -> Json {
    if entries.is_empty() {
        return Json::Null;
    }
    let Ok(wire) = serde_json::to_string(entries) else {
        return Json::Null;
    };
    serde_json::from_str::<Json>(&wire).unwrap_or(Json::Null)
}
