use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;

use betterlite_config::sections::fallback_plans::chains::{
    FallbackChainEntry, FallbackTarget, ParameterizedTarget,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::{FailedHop, Walk};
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
use indexmap::IndexMap;

use super::error_classes::context;
use super::fallback_helpers::{AttemptKind, Source};

pub(super) type Targets = Arc<[FallbackTarget]>;
pub(super) type Entries = Option<Arc<[FallbackChainEntry]>>;

#[derive(Default)]
pub(super) struct Ordered {
    pub(super) targets: Targets,
    pub(super) offset: usize,
}

#[derive(Default)]
pub(super) struct OrderCache {
    groups: BTreeMap<(String, Vec<i64>), Targets>,
}

impl OrderCache {
    pub(super) fn remaining(
        &mut self,
        group: &str,
        levels: &[Option<i64>],
        current: Option<i64>,
    ) -> Ordered {
        let mut orders: Vec<_> = levels.iter().flatten().copied().collect();
        orders.sort_unstable();
        orders.dedup();
        let offset = current
            .or_else(|| orders.first().copied())
            .map_or(0, |order| orders.partition_point(|level| *level <= order));
        // The full set stays shared when a request fallback moves the current order backwards.
        let targets = self
            .groups
            .entry((group.to_owned(), orders))
            .or_insert_with_key(|(model, sorted_orders)| {
                sorted_orders
                    .iter()
                    .map(|level| {
                        let order = (String::from("_target_order"), JsonValue::from(*level));
                        FallbackTarget::Parameters(ParameterizedTarget {
                            model: model.clone(),
                            parameters: IndexMap::from([order]),
                        })
                    })
                    .collect()
            });
        Ordered {
            targets: Arc::clone(targets),
            offset,
        }
    }
}

// The three chains one request walks; None is a chain the request and the router both leave unset.
#[derive(Clone)]
pub(super) struct ParsedChains {
    pub(super) fallbacks: Entries,
    pub(super) context_window: Entries,
    pub(super) content_policy: Entries,
    pub(super) client_format: bool,
    // The engine pops the raw flag and can only stamp it when a metadata bucket exists.
    pub(super) disabled: bool,
}

impl ParsedChains {
    pub(super) fn new(run: &FallbackRun) -> Result<Self, RouterError> {
        Ok(Self {
            fallbacks: parse_chain("fallbacks", &run.fallbacks)?,
            context_window: parse_chain("context_window_fallbacks", &run.context_window_fallbacks)?,
            content_policy: parse_chain("content_policy_fallbacks", &run.content_policy_fallbacks)?,
            client_format: matches!(
                &run.fallbacks,
                Json::List(entries) if has_client_fallback_format(Some(entries))
            ),
            disabled: matches!(run.request.get("disable_fallbacks"), Some(Json::Bool(true))),
        })
    }

    // the client-side fallbacks, run in order as their own targets
    pub(super) fn client_targets(list: Option<&[FallbackChainEntry]>) -> Targets {
        let entries = list.unwrap_or_default().iter();
        entries
            .filter_map(|entry| match entry {
                FallbackChainEntry::Target(target) => Some(target.clone()),
                FallbackChainEntry::Group(_) => None,
            })
            .collect()
    }
}

#[derive(Default)]
pub(super) struct NestedChains {
    by_value: BTreeMap<String, (Entries, Option<Targets>)>,
}

impl NestedChains {
    pub(super) fn for_hop(
        &mut self,
        source: &Source,
        client: &Targets,
        failed: &FailedHop<'_>,
        walk: &Walk<'_, '_>,
    ) -> Result<(ParsedChains, Targets), FallbackError> {
        let mut chains = source.chains.as_ref().clone();
        let mut targets = Arc::clone(client);
        if walk.state.in_fallback
            && let AttemptKind::Async(attempt) = &source.kind
            && attempt.delegate_nested_fallbacks()
        {
            self.apply(&mut chains, &mut targets, failed.request)?;
        }
        Ok((chains, targets))
    }

    // Parameterized targets override only the lists they supply. The engine restores the request for siblings.
    fn apply(
        &mut self,
        chains: &mut ParsedChains,
        targets: &mut Targets,
        request: &RequestMap,
    ) -> Result<(), FallbackError> {
        for (field, entries) in [
            ("fallbacks", &mut chains.fallbacks),
            ("context_window_fallbacks", &mut chains.context_window),
            ("content_policy_fallbacks", &mut chains.content_policy),
        ] {
            let Some(value) = request.get(field) else {
                continue;
            };
            let (parsed, direct) = self.cached(field, value)?;
            entries.clone_from(parsed);
            if field == "fallbacks" {
                chains.client_format = direct.is_some();
                if let Some(client) = direct {
                    *targets = Arc::clone(client);
                }
            }
        }
        Ok(())
    }

    fn cached(
        &mut self,
        field: &str,
        value: &Json,
    ) -> Result<&(Entries, Option<Targets>), FallbackError> {
        let invalid = || FallbackError::InvalidField {
            field: field.to_owned(),
            expected: "a fallback list",
        };
        let wire = serde_json::to_string(value).map_err(|_error| invalid())?;
        match self.by_value.entry(wire) {
            Entry::Occupied(held) => Ok(held.into_mut()),
            Entry::Vacant(slot) => {
                let parsed = decode_chain(value).map_err(|_error| invalid())?;
                let direct =
                    matches!(value, Json::List(items) if has_client_fallback_format(Some(items)))
                        .then(|| ParsedChains::client_targets(parsed.as_deref()));
                Ok(slot.insert((parsed, direct)))
            }
        }
    }
}

fn decode_chain(value: &Json) -> Result<Entries, serde_json::Error> {
    let Json::List(entries) = value else {
        let parsed: Option<Vec<FallbackChainEntry>> =
            serde_json::from_str(&serde_json::to_string(value)?)?;
        return Ok(parsed.map(Arc::from));
    };
    let direct = has_client_fallback_format(Some(entries));
    let parsed = entries.iter().map(|entry| {
        // Decoding a parameterized target would pull model out of its wire position.
        if !direct
            && let Json::Object(fields) = entry
            && let Some((name, Json::List(targets))) = fields.first()
        {
            let list = serde_json::from_str(&serde_json::to_string(targets)?)?;
            return Ok(FallbackChainEntry::Group(IndexMap::from([(
                name.clone(),
                list,
            )])));
        }
        serde_json::from_str(&serde_json::to_string(entry)?)
    });
    parsed.collect::<Result<_, _>>().map(Some)
}

// a fallback list is typed list | None, so any other value is the caller's error, named by its field
pub(super) fn parse_chain(field: &str, value: &Json) -> Result<Entries, RouterError> {
    decode_chain(value).map_err(|error| {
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
