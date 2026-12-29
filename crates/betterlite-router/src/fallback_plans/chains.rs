use std::collections::{BTreeMap, BTreeSet};
use std::slice;

use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::resolution::inferred::inferred_provider;
use indexmap::IndexMap;
use strum::VariantArray as _;

use crate::fallback_attempts::targets::has_client_fallback_format;

pub fn client_targets(entries: &[FallbackChainEntry]) -> impl Iterator<Item = &FallbackTarget> {
    entries.iter().filter_map(|entry| match entry {
        FallbackChainEntry::Target(target) => Some(target),
        FallbackChainEntry::Group(_) => None,
    })
}

pub fn decode_chain(value: &Json) -> Result<Option<Vec<FallbackChainEntry>>, serde_json::Error> {
    let Json::List(entries) = value else {
        return serde_json::from_str(&serde_json::to_string(value)?);
    };
    if has_client_fallback_format(Some(entries)) {
        return serde_json::from_str(&serde_json::to_string(entries)?);
    }
    entries
        .iter()
        .map(lookup_entry)
        .collect::<Result<_, _>>()
        .map(Some)
}

fn lookup_entry(entry: &Json) -> Result<FallbackChainEntry, serde_json::Error> {
    // Deserializing a parameterized target first would pull model out of its wire position.
    if let Json::Object(fields) = entry
        && let Some((name, Json::List(targets))) = fields.first()
    {
        let list = serde_json::from_str(&serde_json::to_string(targets)?)?;
        return Ok(FallbackChainEntry::Group(IndexMap::from([(
            name.to_owned(),
            list,
        )])));
    }
    serde_json::from_str(&serde_json::to_string(entry)?)
}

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
}

pub struct TargetList<'plan> {
    pub targets: &'plan [FallbackTarget],
    pub generic: bool,
}

#[must_use]
pub fn get_fallback_model_group<'plan>(
    chain: &'plan [FallbackChainEntry],
    model_group: &str,
    names: &ProviderNames<'_>,
) -> Option<ChainMatch<'plan>> {
    let (specific, generic) = lookup_group(chain, model_group, names);
    let targets = specific.or(generic)?;
    Some(ChainMatch {
        targets: targets.iter().collect(),
        generic: specific.is_none(),
    })
}

fn lookup_group<'plan>(
    chain: &'plan [FallbackChainEntry],
    model_group: &str,
    names: &ProviderNames<'_>,
) -> (
    Option<&'plan [FallbackTarget]>,
    Option<&'plan [FallbackTarget]>,
) {
    let prefixed = prefixed_model_group(model_group, chain, names);
    let mut generic: Option<&'plan [FallbackTarget]> = None;
    let mut stripped: Option<&'plan [FallbackTarget]> = None;
    let mut resolved = None;
    for entry in chain {
        match entry {
            FallbackChainEntry::Group(group) => {
                let Some((name, targets)) = group.iter().next() else {
                    continue;
                };
                if name == model_group {
                    resolved = Some(targets.as_slice());
                    break;
                }
                let matched = prefixed.as_deref() == Some(name.as_str())
                    || stripped_model_group(model_group, name, names);
                if matched {
                    stripped = Some(targets.as_slice());
                } else if name == "*" {
                    generic = Some(targets.as_slice());
                }
            }
            FallbackChainEntry::Target(target @ FallbackTarget::Model(_)) => {
                resolved = Some(slice::from_ref(target));
            }
            // Only a bare string is unconditional during group lookup. Client lists run separately.
            FallbackChainEntry::Target(FallbackTarget::Parameters(_)) => {}
        }
    }
    (resolved.or(stripped), generic)
}

#[must_use]
pub fn resolve_for_lookup_groups<'plan>(
    chain: &'plan [FallbackChainEntry],
    lookup_groups: &[&str],
    names: &ProviderNames<'_>,
) -> Option<ChainMatch<'plan>> {
    let found = lookup_targets(chain, lookup_groups, names)?;
    Some(ChainMatch {
        targets: found.targets.iter().collect(),
        generic: found.generic,
    })
}

#[must_use]
pub fn lookup_targets<'plan>(
    chain: &'plan [FallbackChainEntry],
    lookup_groups: &[&str],
    names: &ProviderNames<'_>,
) -> Option<TargetList<'plan>> {
    let mut generic = None;
    for group in lookup_groups {
        let (specific, wildcard) = lookup_group(chain, group, names);
        if let Some(targets) = specific {
            return Some(TargetList {
                targets,
                generic: false,
            });
        }
        generic = generic.or(wildcard);
    }
    generic.map(|targets| TargetList {
        targets,
        generic: true,
    })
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
    chain: &[FallbackChainEntry],
    names: &ProviderNames<'_>,
) -> Option<String> {
    if model_group.contains('/') {
        return None;
    }
    let listed = chain.iter().any(|entry| {
        let FallbackChainEntry::Group(group) = entry else {
            return false;
        };
        let Some(key) = group.keys().next() else {
            return false;
        };
        key.strip_suffix(model_group)
            .is_some_and(|prefix| prefix.ends_with('/'))
    });
    if !listed {
        return None;
    }
    let provider = names.inferred(model_group)?;
    Some(format!("{provider}/{model_group}"))
}
