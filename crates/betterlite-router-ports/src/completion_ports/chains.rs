use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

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
    self, ProviderNames, View, decode_targets, resolve_for_lookup_groups,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use indexmap::IndexMap;
use tokio::sync::OnceCell;

use super::error_classes::context;
use super::errors::text;
use super::fallback_helpers::{AttemptKind, Source};

pub(super) type Targets = Arc<[FallbackTarget]>;
pub(super) type Entries = chains::Entries;

#[derive(Default)]
pub(super) struct Ordered {
    pub(super) levels: Arc<[i64]>,
    pub(super) model: String,
    pub(super) offset: usize,
}

#[derive(Default)]
pub(super) struct OrderCache {
    pub(super) levels: BTreeSet<Arc<[i64]>>,
}

// The three chains one request walks; Absent is a chain the request and the router both leave unset.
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
        let model = text(&run.request, "model").unwrap_or_default();
        let fallbacks = parse_list("fallbacks", &run.fallbacks, model)?;
        Ok(Self {
            client_format: matches!(fallbacks, Entries::Direct(_)),
            fallbacks,
            context_window: parse_chain("context_window_fallbacks", &run.context_window_fallbacks)?,
            content_policy: parse_chain("content_policy_fallbacks", &run.content_policy_fallbacks)?,
            disabled: matches!(run.request.get("disable_fallbacks"), Some(Json::Bool(true))),
        })
    }

    // the client-side fallbacks, run in order as their own targets
    pub(super) fn client_targets(list: View<'_>) -> Targets {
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
            let (parsed, direct) =
                self.cached(field, value, text(request, "model").unwrap_or_default())?;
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
        field: &str,
        value: &Json,
        model: &str,
    ) -> Result<&(Entries, Option<Targets>), FallbackError> {
        let invalid = || FallbackError::InvalidField {
            field: field.to_owned(),
            expected: "a fallback list",
        };
        let wire = serde_json::to_string(&(field, model, value)).map_err(|_error| invalid())?;
        match self.by_value.entry(wire) {
            Entry::Occupied(held) => Ok(held.into_mut()),
            Entry::Vacant(slot) => {
                let parsed = parse_list(field, value, model).map_err(|_error| invalid())?;
                let direct = matches!(parsed, Entries::Direct(_))
                    .then(|| ParsedChains::client_targets(parsed.as_deref()));
                Ok(slot.insert((parsed, direct)))
            }
        }
    }
}

fn parse_list(field: &str, value: &Json, model: &str) -> Result<Entries, RouterError> {
    if field == "fallbacks"
        && let Json::List(items) = value
        && has_client_fallback_format(Some(items))
    {
        let targets = decode_targets(items, model).ok_or_else(|| bad_list(field))?;
        let direct = targets
            .into_iter()
            .map(FallbackChainEntry::Target)
            .collect();
        return Ok(Entries::Direct(direct));
    }
    parse_chain(field, value)
}

fn bad_list(field: &str) -> RouterError {
    let message = format!("{field} is not a valid fallback list");
    RouterError::from(ErrorClass::BadRequest(Box::new(
        ResponseDetails::<400>::from(context(message, None, Some(""))),
    )))
}

pub(super) fn parse_chain(field: &str, value: &Json) -> Result<Entries, RouterError> {
    if matches!(value, Json::Null) {
        return Ok(Entries::Absent);
    }
    let Json::List(items) = value else {
        return Err(bad_list(field));
    };
    let mut keys = Vec::new();
    let mut values = Vec::new();
    for item in items {
        if let Json::Text(name) = item {
            let target = FallbackTarget::Model(name.clone());
            keys.push(FallbackChainEntry::Target(target));
            values.push(None);
        } else if let Json::Object(fields) = item {
            let mut group = IndexMap::new();
            values.push(fields.first().map(|(key, raw)| {
                group.insert(key.clone(), Vec::new());
                (raw.clone(), OnceCell::new())
            }));
            keys.push(FallbackChainEntry::Group(group));
        } else {
            return Err(bad_list(field));
        }
    }
    Ok(Entries::Lookup(Arc::from(keys), Arc::from(values)))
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
    entries: View<'chain>,
    lookup_groups: &[&str],
    names: &ProviderNames<'_>,
    attempted: &AttemptedTargets,
) -> ChainState<'chain> {
    let View::Lookup(keys, values) = entries else {
        return ChainState::Absent;
    };
    let Some(mut found) = resolve_for_lookup_groups(keys, lookup_groups, names) else {
        return ChainState::Unresolved;
    };
    if let Some(Some((raw, cell))) = values.get(found.index) {
        if cell.get().is_none() {
            let Json::List(items) = raw else {
                return ChainState::Unresolved;
            };
            let Some(decoded) =
                decode_targets(items, lookup_groups.first().copied().unwrap_or_default())
            else {
                return ChainState::Unresolved;
            };
            drop(cell.set(decoded));
        }
        found.targets = cell.get().into_iter().flatten().collect();
    }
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
        has_unattempted: has_unattempted_targets(&found.targets, attempted),
        targets: found.targets,
        decided,
    })
}
