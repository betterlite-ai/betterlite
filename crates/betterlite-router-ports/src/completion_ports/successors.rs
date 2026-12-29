mod walk;
mod weighted;

use std::collections::BTreeMap;
use std::ptr::from_ref;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::engine::{FailedHop, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::{
    FallbackFailure, FallbackSuccessor, MetadataBucket, OrderExternal, OrderFallbacks,
    OrdinaryFallbacks, StopReason, SuccessorRequest, TargetSource, WeightedFailover,
};
use betterlite_router::fallback_categories::decide::decide;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request, get_pre_routing_selection,
};
use betterlite_router::router_predicates::JsonMap;
use betterlite_sdk::router_completion::types::RouterError;

use super::chains::{
    ChainState, NestedChains, OrderCache, Ordered, ParsedChains, Targets, resolve,
};
use super::errors::{EXCLUDED_IDS, integer, text};
use super::fallback_helpers::Source;
use super::fallback_support::{fallback_error, provider_failure};
use crate::call_ports::fallbacks::WalkErrors;
use crate::proxy_router::indexes::RouterIndexes;

pub(super) struct Successors {
    pub(super) source: Arc<Source>,
    errors: Arc<Mutex<WalkErrors>>,
    returned: Option<RouterError>,
    weighted: bool,
    client_targets: Targets,
    groups: BTreeMap<usize, Targets>,
    orders: OrderCache,
    nested: NestedChains,
}

enum Next {
    Stop,
    Run(Targets),
    Ordered(Ordered, Targets),
    Weighted(Vec<FallbackTarget>, weighted::Exclusions),
}

struct Resolved<'chain> {
    window: ChainState<'chain>,
    policy: ChainState<'chain>,
    ordinary: ChainState<'chain>,
    client: bool,
}

impl<'chain> Resolved<'chain> {
    const fn ordinary(&self) -> OrdinaryFallbacks<'_> {
        if self.client {
            return OrdinaryFallbacks::NonStandard(self.ordinary.chain());
        }
        match self.ordinary {
            ChainState::Absent => OrdinaryFallbacks::Absent,
            ChainState::Unresolved | ChainState::Resolved(_) => {
                OrdinaryFallbacks::Standard(self.ordinary.chain())
            }
        }
    }

    fn ordered(&self, failure: FallbackFailure, orders: Ordered) -> Option<Ordered> {
        if failure.skips_order_fallback() || orders.targets.len() < 2 {
            return None;
        }
        let external = self.client
            || matches!(&self.ordinary, ChainState::Resolved(found) if !found.targets.is_empty());
        (orders.offset < orders.targets.len() || external).then_some(orders)
    }

    // The policy chooses the tail without allocating another list of order targets.
    fn decide_tail(
        &self,
        failed: &FailedHop<'_>,
        class: &ErrorClass,
        disabled: bool,
        weighted_failover: WeightedFailover<'_>,
    ) -> FallbackSuccessor {
        let group = failed.group.as_deref();
        decide(&SuccessorRequest {
            failure: failure_of(class),
            original_model_group: group,
            disable_fallbacks: disabled,
            guardrail_intervention: matches!(class, ErrorClass::GuardrailRaised(_)),
            order: OrderFallbacks {
                model_group: group.unwrap_or_default(),
                deployment_orders: &[],
                current_target: None,
                external: OrderExternal::Absent,
            },
            weighted_failover,
            context_window: self.window.chain(),
            content_policy: self.policy.chain(),
            ordinary: self.ordinary(),
        })
    }

    const fn source(&self, source: TargetSource) -> &ChainState<'chain> {
        match source {
            TargetSource::ContextWindow => &self.window,
            TargetSource::ContentPolicy => &self.policy,
            TargetSource::Ordinary => &self.ordinary,
        }
    }
}

impl Successors {
    pub(super) fn new(source: Arc<Source>, errors: Arc<Mutex<WalkErrors>>, weighted: bool) -> Self {
        let chains = &source.chains;
        let client_targets =
            ParsedChains::direct_targets(chains.fallbacks.as_deref(), chains.client_format)
                .unwrap_or_default();
        Self {
            source,
            errors,
            returned: None,
            weighted,
            client_targets,
            nested: NestedChains::default(),
            groups: BTreeMap::new(),
            orders: OrderCache::default(),
        }
    }

    pub(super) fn finish_failure(&mut self, error: FallbackError) -> RouterError {
        // The retry engine may have stamped the class with retry counts after dispatch.
        if let Some(mut attempt) = self.returned.take()
            && let FallbackError::Provider(failure) = error
        {
            attempt.class = failure.error;
            return attempt;
        }
        fallback_error(error)
    }

    fn resolved<'plan>(
        chains: &'plan ParsedChains,
        lookup: &[&str],
        walk: &Walk<'_, '_>,
    ) -> Resolved<'plan> {
        let names = walk.run.names;
        let attempted = &walk.state.attempted;
        let ordinary = if chains.client_format {
            ChainState::Absent
        } else {
            resolve(chains.fallbacks.as_deref(), lookup, names, attempted)
        };
        Resolved {
            window: resolve(chains.context_window.as_deref(), lookup, names, attempted),
            policy: resolve(chains.content_policy.as_deref(), lookup, names, attempted),
            ordinary,
            client: chains.client_format,
        }
    }

    fn deployments(
        &self,
        group: &str,
        request: &JsonMap,
        indexes: &RouterIndexes,
    ) -> Result<Vec<DeploymentSpec>, FallbackError> {
        let team_id = request.get("metadata").and_then(|value| {
            let Json::Object(metadata) = value else {
                return None;
            };
            text(metadata, "user_api_key_team_id")
        });
        self.source
            .router
            .catalog_queries(&self.source.snapshot, indexes)
            .lookup
            .get_model_list(Some(group), team_id)
            .map_err(|error| {
                FallbackError::Provider(Box::new(provider_failure(RouterError::from(
                    error.to_string(),
                ))))
            })
    }

    async fn next(
        &mut self,
        failed: &mut FailedHop<'_>,
        walk: &Walk<'_, '_>,
    ) -> Result<Next, FallbackError> {
        if failed.depth >= failed.max_fallbacks {
            return Ok(Next::Stop);
        }
        let state = request_metadata(failed.request);
        let group = failed.group.as_deref();
        let (chains, client) =
            self.nested
                .for_hop(&self.source, &self.client_targets, failed, walk)?;
        let resolved = Self::resolved(&chains, &fallback_lookup_groups(&state, group), walk);
        let selected = get_pre_routing_selection(&state);
        let order_group = selected.or(group).unwrap_or_default();
        let indexes = self.source.router.indexes_snapshot();
        let deployments = self.deployments(order_group, failed.request, &indexes)?;
        let pool = weighted::Pool::load(self, failed, &indexes, &deployments).await;
        let class = failed.error.class();
        let current = failed.request.get("_target_order").and_then(integer);
        let orders = self.orders.remaining(order_group, &deployments, current);
        let ordered = resolved.ordered(failure_of(&class), orders);
        let decision = resolved.decide_tail(
            failed,
            &class,
            fallbacks_disabled_for_request(&state, chains.disabled),
            pool.plan(failed, self.weighted && ordered.is_none()),
        );
        failed.request.shift_remove(EXCLUDED_IDS);
        Ok(self.targets_for(
            (decision, pool.bucket),
            &resolved,
            failed.request,
            (ordered, client),
        ))
    }

    fn targets_for(
        &mut self,
        (decision, bucket): (FallbackSuccessor, MetadataBucket),
        resolved: &Resolved<'_>,
        request: &mut JsonMap,
        (ordered, client): (Option<Ordered>, Targets),
    ) -> Next {
        let tail = match decision {
            FallbackSuccessor::Stop(StopReason::NoFallbackChain) if ordered.is_some() => {
                Arc::default()
            }
            FallbackSuccessor::Stop(_) => return Next::Stop,
            FallbackSuccessor::RunWeightedFailover {
                targets,
                excluded_deployment_ids,
            } => return weighted::targets(request, bucket, targets, excluded_deployment_ids),
            FallbackSuccessor::RunClientFallbacks => client,
            FallbackSuccessor::RunTargets { source, .. } => self.shared(resolved.source(source)),
            FallbackSuccessor::RunOrder { .. } => self.shared(&resolved.ordinary),
        };
        match ordered {
            Some(orders) => Next::Ordered(orders, tail),
            None => Next::Run(tail),
        }
    }

    pub(super) fn shared(&mut self, state: &ChainState<'_>) -> Targets {
        let ChainState::Resolved(found) = state else {
            return Arc::default();
        };
        let Some(first) = found.targets.first() else {
            return Arc::default();
        };
        // A resolved group supplies its entire list. The source and nested cache keep addresses stable.
        let key = from_ref(first).addr();
        let cached = self
            .groups
            .entry(key)
            .or_insert_with(|| Arc::from(found.targets));
        Arc::clone(cached)
    }
}

const fn failure_of(class: &ErrorClass) -> FallbackFailure {
    if matches!(class, ErrorClass::ContextWindowExceeded(_)) {
        FallbackFailure::ContextWindow
    } else if matches!(class, ErrorClass::ContentPolicyViolation(_)) {
        FallbackFailure::ContentPolicy
    } else {
        FallbackFailure::Ordinary
    }
}
