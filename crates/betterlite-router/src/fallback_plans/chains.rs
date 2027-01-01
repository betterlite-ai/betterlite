use std::collections::{BTreeMap, BTreeSet};
use std::mem::swap;
use std::slice;
use std::sync::Arc;

use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::resolution::inferred::inferred_provider;
use strum::VariantArray as _;
use tokio::sync::OnceCell;

// The caller owns the resolver's tables, the same split the guardrails crate uses for its provider names.
pub struct ProviderNames<'context> {
    pub catalog: &'context ModelCatalog,
    pub known_model_names: &'context BTreeSet<String>,
    pub custom_providers: &'context BTreeSet<String>,
    pub environment: &'context BTreeMap<String, String>,
    pub registry: &'context JSONProviderRegistry,
}

// providers.json registers these slugs, but litellm.types.utils.LlmProviders does not, so provider_list lacks them.
const REGISTRY_ONLY_PROVIDERS: [ProviderId; 8] = [
    ProviderId::Abliteration,
    ProviderId::Aihubmix,
    ProviderId::Crusoe,
    ProviderId::Empiriolabs,
    ProviderId::Gmi,
    ProviderId::Llamagate,
    ProviderId::Sarvam,
    ProviderId::Veniceai,
];

impl ProviderNames<'_> {
    // litellm.provider_list is list(LlmProviders) plus each custom_provider_map provider (custom_llm_setup).
    fn slugs(&self) -> impl Iterator<Item = &str> {
        let listed = ProviderId::VARIANTS
            .iter()
            .filter(|provider| !REGISTRY_ONLY_PROVIDERS.contains(provider))
            .map(|provider| <&'static str>::from(*provider));
        listed.chain(self.custom_providers.iter().map(String::as_str))
    }

    fn inferred(&self, model: &str) -> Option<String> {
        let context = ResolutionContext {
            catalog: self.catalog,
            known_model_names: self.known_model_names,
            custom_providers: self.custom_providers,
            environment: self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        inferred_provider(model, &context).map(|provider| provider.slug().to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainMatch<'plan> {
    pub targets: Vec<&'plan FallbackTarget>,
    pub generic: bool,
    pub index: usize,
}

#[must_use]
pub fn get_fallback_model_group<'plan>(
    chain: &'plan [FallbackChainEntry],
    model_group: &str,
    names: &ProviderNames<'_>,
) -> Option<ChainMatch<'plan>> {
    let prefixed = prefixed_model_group(model_group, &chain_keys(chain), names);
    let mut generic = None;
    let mut stripped = None;
    let mut resolved = None;
    for (index, entry) in chain.iter().enumerate() {
        match entry {
            FallbackChainEntry::Group(group) => {
                let Some((name, targets)) = group.iter().next() else {
                    return select(Some((index, &[])), None);
                };
                if name == model_group {
                    resolved = Some((index, targets.as_slice()));
                    break;
                }
                let matched = prefixed.as_deref() == Some(name.as_str())
                    || stripped_model_group(model_group, name, names);
                if matched {
                    stripped = Some((index, targets.as_slice()));
                }
                if name == "*" {
                    generic = Some((index, targets.as_slice()));
                }
            }
            FallbackChainEntry::Target(target @ FallbackTarget::Model(_)) => {
                resolved = Some((index, slice::from_ref(target)));
            }
            // Only a bare string is unconditional during group lookup. Client lists run separately.
            FallbackChainEntry::Target(FallbackTarget::Parameters(_)) => {}
        }
    }
    select(resolved.or(stripped), generic)
}

fn chain_keys(chain: &[FallbackChainEntry]) -> Vec<&str> {
    chain
        .iter()
        .filter_map(|entry| match entry {
            FallbackChainEntry::Group(group) => group.keys().next().map(String::as_str),
            FallbackChainEntry::Target(_) => None,
        })
        .collect()
}

fn select<'plan>(
    resolved: Option<(usize, &'plan [FallbackTarget])>,
    generic: Option<(usize, &'plan [FallbackTarget])>,
) -> Option<ChainMatch<'plan>> {
    if let Some((index, targets)) = resolved {
        return Some(ChainMatch {
            targets: targets.iter().collect(),
            generic: false,
            index,
        });
    }
    generic.map(|(index, targets)| ChainMatch {
        targets: targets.iter().collect(),
        generic: true,
        index,
    })
}

#[must_use]
pub fn resolve_for_lookup_groups<'plan>(
    chain: &'plan [FallbackChainEntry],
    lookup_groups: &[&str],
    names: &ProviderNames<'_>,
) -> Option<ChainMatch<'plan>> {
    // Keep a generic match only until the first specific result, but check every group for errors.
    let mut generic: Option<ChainMatch<'plan>> = None;
    for group in lookup_groups {
        let Some(found) = get_fallback_model_group(chain, group, names) else {
            continue;
        };
        if matches!(chain.get(found.index)?, FallbackChainEntry::Group(map) if map.is_empty()) {
            return Some(found);
        }
        if generic.as_ref().is_none_or(|prior| prior.generic) {
            generic = Some(found);
        }
    }
    generic
}

// LiteLLM strips every occurrence with str.replace, so a group naming its provider twice loses both
fn stripped_model_group(model_group: &str, fallback_key: &str, names: &ProviderNames<'_>) -> bool {
    for slug in names.slugs() {
        let Some(rest) = model_group.strip_prefix(slug) else {
            continue;
        };
        if !rest.starts_with('/') {
            continue;
        }
        let prefix = format!("{slug}/");
        if model_group.replace(&prefix, "") == fallback_key {
            return true;
        }
    }
    false
}

fn prefixed_model_group(
    model_group: &str,
    fallback_keys: &[&str],
    names: &ProviderNames<'_>,
) -> Option<String> {
    if model_group.contains('/') {
        return None;
    }
    let listed = fallback_keys.iter().any(|key| {
        key.strip_suffix(model_group)
            .is_some_and(|prefix| prefix.ends_with('/'))
    });
    if !listed {
        return None;
    }
    let provider = names.inferred(model_group)?;
    Some(format!("{provider}/{model_group}"))
}

#[must_use]
pub fn bind_target(decoded: &FallbackTarget, current: &str) -> FallbackTarget {
    let mut target = decoded.clone();
    if let FallbackTarget::Parameters(params) = &mut target
        && params.parameters.contains_key("model")
    {
        current.clone_into(&mut params.model);
    }
    target
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("invalid fallback entry in {}", .0.unwrap_or("empty lookup object"))]
pub struct InvalidList(pub Option<&'static str>);

const CHAINS: &str = "fallbacks context_window_fallbacks content_policy_fallbacks";
pub type Candidate = Result<(FallbackTarget, Json), InvalidList>;
pub type Pending = (Option<Json>, OnceCell<Arc<[Candidate]>>);

pub fn decode_target(item: &Json, field: &'static str) -> Candidate {
    let mut value = item.clone();
    let omitted = matches!(item, Json::Object(fields) if !fields.contains_key("model"));
    if let (true, Json::Object(fields)) = (omitted, &mut value) {
        fields.insert("model".to_owned(), Json::Text(String::new()));
    }
    let decoded = serde_json::to_string(&value).and_then(|wire| serde_json::from_str(&wire));
    let mut target = decoded.map_err(|_error| InvalidList(Some(field)))?;
    if let (true, FallbackTarget::Parameters(params)) = (omitted, &mut target) {
        // attempt_key sees an absent model as null. apply_target writes the execution model last.
        params.parameters.entry("model".to_owned()).or_default();
    }
    if let Json::Object(fields) = &mut value {
        fields.retain(|key, _| {
            key == "router_settings_override" || CHAINS.split(' ').any(|name| name == key)
        });
    }
    Ok((target, value))
}

#[derive(Clone, Copy)]
pub enum RequestList<Keys, Values> {
    Absent,
    Present(Keys, Values, &'static str, bool),
}

pub type Entries = RequestList<Arc<[FallbackChainEntry]>, Arc<[Pending]>>;
pub type View<'list> = RequestList<&'list [FallbackChainEntry], &'list [Pending]>;

impl Entries {
    #[must_use]
    pub fn as_deref(&self) -> View<'_> {
        match self {
            Self::Absent => View::Absent,
            Self::Present(keys, raw, field, flag) => View::Present(keys, raw, field, *flag),
        }
    }
}

impl<'list> View<'list> {
    pub fn map<T>(self, read: fn(&'list [FallbackChainEntry]) -> T) -> Option<T> {
        match self {
            Self::Absent => None,
            Self::Present(keys, ..) => Some(read(keys)),
        }
    }

    #[must_use]
    pub const fn unwrap_or_default(self) -> &'list [FallbackChainEntry] {
        match self {
            Self::Absent => &[],
            Self::Present(keys, ..) => keys,
        }
    }
}

// Search merges router settings through sorted JSON maps. Retain the matching ordered list for dispatch.
pub struct SearchChains(pub JsonObject);

impl SearchChains {
    #[must_use]
    pub fn ordered<'input>(&'input self, field: &str, merged: &'input Json) -> &'input Json {
        let original = match self.0.get("router_settings_override") {
            Some(Json::Object(settings)) => self.0.get(field).or_else(|| settings.get(field)),
            None | Some(_) => self.0.get(field),
        };
        original.filter(|list| *list == merged).unwrap_or(merged)
    }
}

// Hooks use sorted JSON maps. Keep their changes and restore the order of untouched chains.
pub fn restore_chains(original: &mut JsonObject, updated: &mut JsonObject) {
    for key in CHAINS.split(' ') {
        if let (Some(left), Some(right)) = (original.get_mut(key), updated.get_mut(key))
            && left == right
        {
            swap(left, right);
        }
    }
    let key = "router_settings_override";
    if let (Some(Json::Object(left)), Some(Json::Object(right))) =
        (original.get_mut(key), updated.get_mut(key))
    {
        restore_chains(left, right);
    }
}
