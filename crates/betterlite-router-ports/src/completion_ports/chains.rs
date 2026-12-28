use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ptr::from_ref;
use std::sync::Arc;

use betterlite_config::sections::fallback_plans::Settings;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::targets::{
    has_client_fallback_format, target_model_group,
};
use betterlite_router::fallback_categories::contracts::{
    FallbackChain, FallbackTarget as PolicyTarget,
};
use betterlite_router::fallback_plans::attempts::{AttemptedTargets, has_unattempted_targets};
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::fallback_plans::plan::resolve_chain;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};

use super::error_classes::context;

pub(super) type Targets = Arc<[FallbackTarget]>;
type Entries = Option<Arc<[FallbackChainEntry]>>;

// The three chains one request walks; None is a chain the request and the router both leave unset.
#[derive(Clone)]
pub(super) struct ParsedChains {
    pub(super) fallbacks: Entries,
    pub(super) context_window: Entries,
    pub(super) content_policy: Entries,
    pub(super) client: Option<Targets>,
    // The engine pops the raw flag and can only stamp it when a metadata bucket exists.
    pub(super) disabled: bool,
}

impl ParsedChains {
    pub(super) fn settings(&self, max_fallbacks: i64) -> Settings {
        Settings {
            fallbacks: self.fallbacks.as_deref().unwrap_or_default().to_vec(),
            context_window_fallbacks: self.context_window.as_deref().unwrap_or_default().to_vec(),
            content_policy_fallbacks: self.content_policy.as_deref().unwrap_or_default().to_vec(),
            max_fallbacks,
            expose_router_debug_in_errors: false,
        }
    }

    pub(super) fn new(run: &FallbackRun) -> Result<Self, RouterError> {
        let fallbacks = parse_chain("fallbacks", &run.fallbacks)?;
        Ok(Self {
            client: client_targets(&run.fallbacks, fallbacks.as_deref()),
            fallbacks,
            context_window: parse_chain("context_window_fallbacks", &run.context_window_fallbacks)?,
            content_policy: parse_chain("content_policy_fallbacks", &run.content_policy_fallbacks)?,
            disabled: matches!(run.request.get("disable_fallbacks"), Some(Json::Bool(true))),
        })
    }
}

fn client_targets(value: &Json, entries: Option<&[FallbackChainEntry]>) -> Option<Targets> {
    let Json::List(items) = value else {
        return None;
    };
    has_client_fallback_format(Some(items)).then(|| {
        entries
            .unwrap_or_default()
            .iter()
            .filter_map(|entry| match entry {
                FallbackChainEntry::Target(target) => Some(target.clone()),
                FallbackChainEntry::Group(_) => None,
            })
            .collect()
    })
}

#[derive(Default)]
pub(super) struct ChainCache {
    nested: BTreeMap<String, (Entries, Option<Targets>)>,
    groups: BTreeMap<usize, Targets>,
}

impl ChainCache {
    // Parameterized targets override only the lists they supply. The engine restores the request for siblings.
    pub(super) fn for_hop(
        &mut self,
        base: &ParsedChains,
        request: &RequestMap,
    ) -> Result<ParsedChains, FallbackError> {
        let mut chains = base.clone();
        for (field, entries) in [
            ("fallbacks", &mut chains.fallbacks),
            ("context_window_fallbacks", &mut chains.context_window),
            ("content_policy_fallbacks", &mut chains.content_policy),
        ] {
            let Some(value) = request.get(field) else {
                continue;
            };
            let invalid = || FallbackError::InvalidField {
                field: field.to_owned(),
                expected: "a fallback list",
            };
            let wire = serde_json::to_string(value).map_err(|_error| invalid())?;
            let cached = match self.nested.entry(wire) {
                Entry::Occupied(held) => held.into_mut(),
                Entry::Vacant(slot) => {
                    let parsed = decode_chain(slot.key()).map_err(|_error| invalid())?;
                    let client = client_targets(value, parsed.as_deref());
                    slot.insert((parsed, client))
                }
            };
            entries.clone_from(&cached.0);
            if field == "fallbacks" {
                chains.client.clone_from(&cached.1);
            }
        }
        Ok(chains)
    }

    pub(super) fn shared(&mut self, state: &ChainState<'_>) -> Targets {
        let ChainState::Resolved(found) = state else {
            return Arc::default();
        };
        let Some(first) = state.targets().first() else {
            return Arc::default();
        };
        // A resolved group supplies its entire list. The source and nested cache keep plan addresses stable.
        let key = from_ref(*first).addr();
        let cached = self
            .groups
            .entry(key)
            .or_insert_with(|| found.targets.iter().copied().cloned().collect());
        Arc::clone(cached)
    }
}

// a fallback list is typed list | None, so any other value is the caller's error, named by its field
fn decode_chain(text: &str) -> Result<Entries, serde_json::Error> {
    serde_json::from_str::<Option<Vec<FallbackChainEntry>>>(text)
        .map(|entries| entries.map(Arc::from))
}

pub(super) fn parse_chain(field: &str, value: &Json) -> Result<Entries, RouterError> {
    let text = serde_json::to_string(value)?;
    decode_chain(&text).map_err(|error| {
        let message = format!("{field} is not a valid fallback list: {error}");
        RouterError::from(ErrorClass::BadRequest(Box::new(
            ResponseDetails::<400>::from(context(message, None, Some(""))),
        )))
    })
}

pub(super) struct Found<'chain> {
    pub(super) targets: Vec<&'chain FallbackTarget>,
    decided: Vec<PolicyTarget>,
    has_unattempted: bool,
}

pub(super) enum ChainState<'chain> {
    Absent,
    Unresolved,
    Resolved(Found<'chain>),
}

impl ChainState<'_> {
    pub(super) fn chain(&self) -> FallbackChain<'_> {
        match self {
            Self::Absent => FallbackChain::Absent,
            Self::Unresolved => FallbackChain::Unresolved,
            Self::Resolved(found) => FallbackChain::Resolved {
                targets: &found.decided,
                has_unattempted: found.has_unattempted,
            },
        }
    }

    // has_unattempted_fallback_target: a request no walk stamped has tried nothing, so a resolved chain counts
    pub(super) fn attempted_by(mut self, attempted: Option<&AttemptedTargets>) -> Self {
        if let Self::Resolved(found) = &mut self {
            found.has_unattempted =
                attempted.is_none_or(|keys| has_unattempted_targets(&found.targets, keys));
        }
        self
    }

    pub(super) fn decided(&self) -> &[PolicyTarget] {
        match self {
            Self::Resolved(found) => &found.decided,
            Self::Absent | Self::Unresolved => &[],
        }
    }

    pub(super) fn targets(&self) -> &[&FallbackTarget] {
        match self {
            Self::Resolved(found) => &found.targets,
            Self::Absent | Self::Unresolved => &[],
        }
    }
}

// _get_fallback_model_group_for_lookup_groups plus has_unattempted_fallback_target over one chain
pub(super) fn resolve<'chain>(
    entries: Option<&'chain [FallbackChainEntry]>,
    lookup_groups: &[&str],
    names: &ProviderNames<'_>,
    attempted: &AttemptedTargets,
) -> ChainState<'chain> {
    let Some(chain) = entries else {
        return ChainState::Absent;
    };
    let Some(found) = resolve_chain(chain, lookup_groups, names, attempted) else {
        return ChainState::Unresolved;
    };
    let decided = found
        .targets
        .iter()
        .map(|target| PolicyTarget {
            model: target_model_group(target).to_owned(),
            target_order: None,
            excluded_deployment_ids: Vec::new(),
        })
        .collect();
    ChainState::Resolved(Found {
        targets: found.targets,
        decided,
        has_unattempted: found.has_unattempted,
    })
}
