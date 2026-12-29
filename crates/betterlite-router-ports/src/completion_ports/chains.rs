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
use betterlite_models::deployment_filters::OrderedDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::engine::{FailedHop, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::targets::has_client_fallback_format;
use betterlite_router::fallback_categories::contracts::FallbackChain;
use betterlite_router::fallback_plans::attempts::{AttemptedTargets, attempt_key};
use betterlite_router::fallback_plans::chains::{
    ProviderNames, client_targets, decode_chain, lookup_targets,
};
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

struct GroupOrders {
    source: Vec<i64>,
    levels: Vec<i64>,
    targets: Targets,
}

impl GroupOrders {
    fn build(group: &str, deployments: &[DeploymentSpec]) -> Self {
        let mut source = Vec::new();
        let mut levels = Vec::new();
        for order in deployments.iter().filter_map(OrderedDeployment::order) {
            source.push(order);
            levels.push(order);
        }
        levels.sort_unstable();
        levels.dedup();
        let targets = levels
            .iter()
            .map(|level| {
                let order = (String::from("_target_order"), JsonValue::from(*level));
                FallbackTarget::Parameters(ParameterizedTarget {
                    model: group.to_owned(),
                    parameters: IndexMap::from([order]),
                })
            })
            .collect();
        Self {
            source,
            levels,
            targets,
        }
    }

    fn after(&self, current: Option<i64>) -> Ordered {
        let attempted = current.or_else(|| self.levels.first().copied());
        let offset = attempted.map_or(0, |order| {
            self.levels.partition_point(|level| *level <= order)
        });
        Ordered {
            targets: Arc::clone(&self.targets),
            offset,
        }
    }
}

#[derive(Default)]
pub(super) struct OrderCache {
    groups: BTreeMap<String, GroupOrders>,
}

impl OrderCache {
    pub(super) fn remaining(
        &mut self,
        group: &str,
        deployments: &[DeploymentSpec],
        current: Option<i64>,
    ) -> Ordered {
        // A team or alias change can give the same group a different set of orders.
        if let Some(cached) = self.groups.get(group)
            && cached
                .source
                .iter()
                .copied()
                .eq(deployments.iter().filter_map(OrderedDeployment::order))
        {
            return cached.after(current);
        }
        let orders = GroupOrders::build(group, deployments);
        let remaining = orders.after(current);
        self.groups.insert(group.to_owned(), orders);
        remaining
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

    pub(super) fn direct_targets(
        entries: Option<&[FallbackChainEntry]>,
        direct: bool,
    ) -> Option<Targets> {
        direct.then(|| {
            client_targets(entries.unwrap_or_default())
                .cloned()
                .collect()
        })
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
    ) -> Result<(Arc<ParsedChains>, Targets), FallbackError> {
        let mut chains = Arc::clone(&source.chains);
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
        chains: &mut Arc<ParsedChains>,
        targets: &mut Targets,
        request: &RequestMap,
    ) -> Result<(), FallbackError> {
        if let Some(value) = request.get("fallbacks") {
            let (entries, direct) = self.cached("fallbacks", value)?;
            let plan = Arc::make_mut(chains);
            plan.fallbacks = entries.as_ref().map(Arc::clone);
            plan.client_format = direct.is_some();
            if let Some(client) = direct {
                *targets = Arc::clone(client);
            }
        }
        if let Some(value) = request.get("context_window_fallbacks") {
            let (entries, _) = self.cached("context_window_fallbacks", value)?;
            Arc::make_mut(chains).context_window = entries.as_ref().map(Arc::clone);
        }
        if let Some(value) = request.get("content_policy_fallbacks") {
            let (entries, _) = self.cached("content_policy_fallbacks", value)?;
            Arc::make_mut(chains).content_policy = entries.as_ref().map(Arc::clone);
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
                let parsed = decode_chain(value)
                    .map_err(|_error| invalid())?
                    .map(Arc::<[FallbackChainEntry]>::from);
                let direct =
                    matches!(value, Json::List(items) if has_client_fallback_format(Some(items)));
                let client = ParsedChains::direct_targets(parsed.as_deref(), direct);
                Ok(slot.insert((parsed, client)))
            }
        }
    }
}

// a fallback list is typed list | None, so any other value is the caller's error, named by its field
pub(super) fn parse_chain(field: &str, value: &Json) -> Result<Entries, RouterError> {
    decode_chain(value)
        .map(|entries| entries.map(Arc::from))
        .map_err(|error| {
            let message = format!("{field} is not a valid fallback list: {error}");
            RouterError::from(ErrorClass::BadRequest(Box::new(
                ResponseDetails::<400>::from(context(message, None, Some(""))),
            )))
        })
}

pub(super) struct Found<'chain> {
    pub(super) targets: &'chain [FallbackTarget],
    has_unattempted: bool,
}

pub(super) enum ChainState<'chain> {
    Absent,
    Unresolved,
    Resolved(Found<'chain>),
}

impl ChainState<'_> {
    pub(super) const fn chain(&self) -> FallbackChain<'_> {
        match self {
            Self::Absent => FallbackChain::Absent,
            Self::Unresolved => FallbackChain::Unresolved,
            Self::Resolved(found) => FallbackChain::Resolved {
                // The policy chooses a source. The walk borrows its targets directly.
                targets: &[],
                has_unattempted: found.has_unattempted,
            },
        }
    }

    // has_unattempted_fallback_target: a request no walk stamped has tried nothing, so a resolved chain counts
    pub(super) fn attempted_by(mut self, attempted: Option<&AttemptedTargets>) -> Self {
        if let Self::Resolved(found) = &mut self {
            found.has_unattempted = attempted.is_none_or(|keys| {
                found
                    .targets
                    .iter()
                    .any(|target| !keys.keys.contains(&attempt_key(target)))
            });
        }
        self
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
    let Some(found) = lookup_targets(chain, lookup_groups, names) else {
        return ChainState::Unresolved;
    };
    ChainState::Resolved(Found {
        targets: found.targets,
        has_unattempted: false,
    })
    .attempted_by(Some(attempted))
}
