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

use crate::fallback_attempts::targets::{has_client_fallback_format, target_model_group};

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
    let mut generic: Option<(usize, &'plan [FallbackTarget])> = None;
    let mut stripped: Option<(usize, &'plan [FallbackTarget])> = None;
    let mut resolved = None;
    for (index, entry) in chain.iter().enumerate() {
        match entry {
            FallbackChainEntry::Group(group) => {
                let Some((name, targets)) = group.iter().next() else {
                    continue;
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
    let (index, targets) = resolved.or(generic)?;
    Some(ChainMatch {
        targets: targets.iter().collect(),
        generic: resolved.is_none(),
        index,
    })
}

#[must_use]
pub fn resolve_for_lookup_groups<'plan>(
    chain: &'plan [FallbackChainEntry],
    lookup_groups: &[&str],
    names: &ProviderNames<'_>,
) -> Option<ChainMatch<'plan>> {
    let mut generic: Option<ChainMatch<'plan>> = None;
    for group in lookup_groups {
        let Some(found) = get_fallback_model_group(chain, group, names) else {
            continue;
        };
        if !found.generic {
            return Some(found);
        }
        generic.get_or_insert(found);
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

// Lookup keys feed the same resolver as configured chains. Only a selected index needs typed targets.
pub type Pending = Option<(Json, OnceCell<Vec<FallbackTarget>>)>;
pub type Entries = RequestList<Arc<[FallbackChainEntry]>, Arc<[Pending]>>;
pub type View<'chain> = RequestList<&'chain [FallbackChainEntry], &'chain [Pending]>;

#[derive(Clone, Copy)]
pub enum RequestList<Keys, Values> {
    Absent,
    Direct(Keys),
    Lookup(Keys, Values),
}

impl Entries {
    #[must_use]
    pub fn as_deref(&self) -> View<'_> {
        match self {
            Self::Absent => View::Absent,
            Self::Direct(items) => View::Direct(items),
            Self::Lookup(keys, values) => View::Lookup(keys, values),
        }
    }
}

impl<'chain> View<'chain> {
    pub fn map<T, F: FnOnce(&'chain [FallbackChainEntry]) -> T>(self, read: F) -> Option<T> {
        match self {
            Self::Absent => None,
            Self::Direct(items) | Self::Lookup(items, _) => Some(read(items)),
        }
    }

    #[must_use]
    pub const fn unwrap_or_default(self) -> &'chain [FallbackChainEntry] {
        match self {
            Self::Absent => &[],
            Self::Direct(items) | Self::Lookup(items, _) => items,
        }
    }
}

#[must_use]
pub fn decode_targets(items: &[Json], model: &str) -> Option<Vec<FallbackTarget>> {
    let mut targets = Vec::new();
    for mut item in items.iter().cloned() {
        if let Json::Object(fields) = &mut item {
            fields.entry("model".to_owned()).or_insert_with(|| {
                let current = targets.last().map_or(model, target_model_group);
                Json::Text(current.to_owned())
            });
            nested_keys(fields);
        }
        targets.push(serde_json::from_str(&serde_json::to_string(&item).ok()?).ok()?);
    }
    Some(targets)
}

// Parameter passthrough uses sorted maps. Discard ignored keys before crossing that boundary.
fn retain_first_keys(items: &mut [Json], direct: bool) {
    for item in items {
        let Json::Object(fields) = item else {
            continue;
        };
        if direct {
            nested_keys(fields);
        } else {
            fields.truncate(1);
            if let Some((_, Json::List(values))) = fields.first_mut() {
                retain_first_keys(values, true);
            }
        }
    }
}

const CHAIN_FIELDS: [&str; 3] = [
    "fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
];

pub fn nested_keys(fields: &mut JsonObject) {
    if let Some(Json::Object(settings)) = fields.get_mut("router_settings_override") {
        nested_keys(settings);
    }
    for field in CHAIN_FIELDS {
        if let Some(Json::List(nested)) = fields.get_mut(field) {
            let direct = field == "fallbacks" && has_client_fallback_format(Some(nested));
            retain_first_keys(nested, direct);
        }
    }
}

// Hooks use sorted JSON maps. Keep their changes and restore the order of untouched chains.
pub fn restore_chains(original: &mut JsonObject, updated: &mut JsonObject) {
    let settings = "router_settings_override";
    if let Some(Json::Object(before)) = original.get_mut(settings)
        && let Some(Json::Object(after)) = updated.get_mut(settings)
    {
        restore_chains(before, after);
    }
    for name in CHAIN_FIELDS {
        if let Some(value) = original.get_mut(name)
            && let Some(result) = updated.get_mut(name)
            && value == result
        {
            swap(value, result);
        }
    }
}
