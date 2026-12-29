use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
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
use betterlite_router::fallback_plans::chains::{
    self, Candidate, InvalidList, ProviderNames, SearchChains, View, decode_target,
    resolve_for_lookup_groups,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use opentelemetry::Context;
use tokio::sync::OnceCell;

use super::error_classes::context;
use super::fallback_helpers::{AttemptKind, Source};

pub(super) type Targets = Arc<[Candidate]>;
pub(super) type Entries = chains::Entries;

#[derive(Default)]
pub(super) struct Ordered {
    pub(super) levels: Arc<[i64]>,
    pub(super) model: String,
    pub(super) offset: usize,
}

#[derive(Default)]
pub(super) struct OrderCache {
    pub(super) groups: BTreeMap<Arc<[i64]>, Arc<[i64]>>,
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
        if orders.len() < 2 {
            return Ordered::default();
        }
        let offset = current
            .or_else(|| orders.first().copied())
            .map_or(0, |order| orders.partition_point(|level| *level <= order));
        // The full set stays shared when a request fallback moves the current order backwards.
        let targets = self
            .groups
            .entry(Arc::from(orders))
            .or_insert_with_key(Arc::clone);
        Ordered {
            levels: Arc::clone(targets),
            model: group.to_owned(),
            offset,
        }
    }
}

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
        let fallbacks = parse_chain("fallbacks", &run.fallbacks)?;
        Ok(Self {
            client_format: matches!(fallbacks, Entries::Present(.., true)),
            fallbacks,
            context_window: parse_chain("context_window_fallbacks", &run.context_window_fallbacks)?,
            content_policy: parse_chain("content_policy_fallbacks", &run.content_policy_fallbacks)?,
            disabled: matches!(run.request.get("disable_fallbacks"), Some(Json::Bool(true))),
        })
    }

    pub(super) fn client_targets(list: View<'_>) -> Targets {
        let View::Present(_, entries, ..) = list else {
            return Arc::default();
        };
        let ready = entries.iter().filter_map(|(_, cell)| cell.get());
        ready.flatten().cloned().collect()
    }
}

#[derive(Default)]
pub(super) struct NestedChains {
    pub(super) invalid: Arc<AtomicBool>,
    pub(super) active: Arc<Mutex<(String, Option<Json>)>>,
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
    pub(super) fn apply(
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
            if field != "fallbacks" {
                continue;
            }
            chains.client_format = direct.is_some();
            if let Some(client) = direct {
                *targets = Arc::clone(client);
            }
        }
        Ok(())
    }

    fn cached(
        &mut self,
        field: &'static str,
        value: &Json,
    ) -> Result<&(Entries, Option<Targets>), FallbackError> {
        let invalid = || FallbackError::InvalidField {
            field: field.to_owned(),
            expected: "a fallback list",
        };
        let wire = serde_json::to_string(&(field, value)).map_err(|_error| invalid())?;
        match self.by_value.entry(wire) {
            Entry::Occupied(held) => Ok(held.into_mut()),
            Entry::Vacant(slot) => {
                let parsed = decode_chain(field, value).map_err(|_error| invalid())?;
                let direct = matches!(parsed, Entries::Present(.., true))
                    .then(|| ParsedChains::client_targets(parsed.as_deref()));
                Ok(slot.insert((parsed, direct)))
            }
        }
    }
}

fn decode_chain(field: &'static str, value: &Json) -> Result<Entries, InvalidList> {
    if matches!(value, Json::Null) {
        return Ok(Entries::Absent);
    }
    let Json::List(items) = value else {
        return Err(InvalidList(field));
    };
    let direct = field == "fallbacks" && has_client_fallback_format(Some(items));
    let (mut keys, mut values) = (Vec::new(), Vec::new());
    for item in items {
        if direct || matches!(item, Json::Text(_)) {
            let decoded = decode_target(item, field)?;
            keys.push(FallbackChainEntry::Target(decoded.0.clone()));
            values.push((None, OnceCell::from(vec![Ok(decoded)])));
        } else if let Json::Object(fields) = item {
            let (name, raw) = fields.first().unzip();
            let group = name.into_iter().map(|key| (key.clone(), Vec::new()));
            keys.push(FallbackChainEntry::Group(group.collect()));
            values.push((raw.cloned(), OnceCell::new()));
        } else {
            return Err(InvalidList(field));
        }
    }
    let pending = Arc::from(values);
    Ok(Entries::Present(Arc::from(keys), pending, field, direct))
}

// a fallback list is typed list | None, so any other value is the caller's error, named by its field
pub(super) fn parse_chain(field: &'static str, value: &Json) -> Result<Entries, RouterError> {
    let scope = Context::current();
    let search = scope.get::<SearchChains>();
    let input = search.map_or(value, |chains| chains.ordered(field, value));
    decode_chain(field, input).map_err(|error| {
        let message = format!("{field} is not a valid fallback list: {error}");
        let details = ResponseDetails::<400>::from(context(message, None, Some("")));
        RouterError::from(ErrorClass::BadRequest(Box::new(details)))
    })
}

pub(super) struct Found<'chain> {
    pub(super) targets: Vec<&'chain Candidate>,
    decoded: Vec<&'chain FallbackTarget>,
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
                attempted.is_none_or(|keys| has_unattempted_targets(&found.decoded, keys));
        }
        self
    }

    pub(super) fn decided(&self) -> &[PolicyTarget] {
        match self {
            Self::Resolved(found) => &found.decided,
            Self::Absent | Self::Unresolved => &[],
        }
    }

    pub(super) fn targets(&self) -> &[&Candidate] {
        match self {
            Self::Resolved(found) => &found.targets,
            Self::Absent | Self::Unresolved => &[],
        }
    }
}

// _get_fallback_model_group_for_lookup_groups plus has_unattempted_fallback_target over one chain
pub(super) fn resolve<'chain>(
    entries: View<'chain>,
    lookup_groups: &[&str],
    names: &ProviderNames<'_>,
    attempted: &AttemptedTargets,
) -> ChainState<'chain> {
    let View::Present(keys, values, field, _) = entries else {
        return ChainState::Absent;
    };
    let found = resolve_for_lookup_groups(keys, lookup_groups, names);
    let Some(selected) = found.and_then(|entry| values.get(entry.index)) else {
        return ChainState::Unresolved;
    };
    let targets = Found::selected(selected, field);
    let valid: Vec<_> = targets.iter().flatten().map(|(target, _)| target).collect();
    let decided = valid
        .iter()
        .map(|target| PolicyTarget {
            model: target_model_group(target).to_owned(),
            target_order: None,
            excluded_deployment_ids: Vec::new(),
        })
        .collect();
    ChainState::Resolved(Found {
        targets: targets.iter().collect(),
        decided,
        has_unattempted: has_unattempted_targets(&valid, attempted),
        decoded: valid,
    })
}
