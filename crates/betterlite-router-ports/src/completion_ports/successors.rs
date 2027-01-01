mod walk;
mod weighted;

use std::sync::{Arc, Mutex};

use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::OrderedDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::engine::{FailedHop, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::{
    FallbackFailure, FallbackSuccessor, MetadataBucket, OrderExternal, OrderFallbacks,
    OrdinaryFallbacks, SuccessorRequest, TargetSource,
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
    fn ordinary(&self) -> OrdinaryFallbacks<'_> {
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

    fn order<'plan>(
        &'plan self,
        model_group: &'plan str,
        deployment_orders: &'plan [Option<i64>],
        request: &JsonMap,
    ) -> OrderFallbacks<'plan> {
        // After the ordered deployments, client fallbacks run as given and group fallbacks as resolved.
        let external = if self.client {
            OrderExternal::ClientFallbacks
        } else {
            match self.ordinary {
                ChainState::Resolved(_) => OrderExternal::Targets(self.ordinary.decided()),
                ChainState::Absent | ChainState::Unresolved => OrderExternal::Absent,
            }
        };
        OrderFallbacks {
            model_group,
            deployment_orders,
            current_target: request.get("_target_order").and_then(integer),
            external,
        }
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
        let client_targets = if source.chains.client_format {
            ParsedChains::client_targets(source.chains.fallbacks.as_deref())
        } else {
            Arc::default()
        };
        Self {
            source,
            errors,
            returned: None,
            weighted,
            client_targets,
            nested: NestedChains::default(),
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
        if self.source.chains.disabled {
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
        let levels: Vec<_> = deployments.iter().map(OrderedDeployment::order).collect();
        let pool = weighted::Pool::load(self, failed, &indexes, &deployments).await;
        let class = failed.error.class();
        let order = resolved.order(order_group, &levels, failed.request);
        let decision = decide(&SuccessorRequest {
            failure: failure_of(&class),
            original_model_group: group,
            disable_fallbacks: fallbacks_disabled_for_request(&state, chains.disabled),
            guardrail_intervention: matches!(class, ErrorClass::GuardrailRaised(_)),
            order,
            weighted_failover: pool.plan(failed, self.weighted),
            context_window: resolved.window.chain(),
            content_policy: resolved.policy.chain(),
            ordinary: resolved.ordinary(),
        });
        failed.request.shift_remove(EXCLUDED_IDS);
        if weighted::stops_at_limit(failed, &decision) {
            return Ok(Next::Stop);
        }
        let plan = (decision, pool.bucket);
        Ok(self.targets_for(plan, &resolved, failed.request, (order, client)))
    }

    fn targets_for(
        &mut self,
        (decision, bucket): (FallbackSuccessor, MetadataBucket),
        resolved: &Resolved<'_>,
        request: &mut JsonMap,
        (order, client): (OrderFallbacks<'_>, Targets),
    ) -> Next {
        match decision {
            FallbackSuccessor::Stop(_) => Next::Stop,
            FallbackSuccessor::RunWeightedFailover {
                targets,
                excluded_deployment_ids,
            } => weighted::targets(request, bucket, targets, excluded_deployment_ids),
            FallbackSuccessor::RunClientFallbacks => Next::Run(client),
            FallbackSuccessor::RunTargets { source, .. } => {
                Next::Run(resolved.source(source).targets())
            }
            FallbackSuccessor::RunOrder {
                client_fallbacks_after,
                ..
            } => {
                let tail = if client_fallbacks_after {
                    client
                } else {
                    resolved.ordinary.targets()
                };
                let orders = self.orders.remaining(
                    order.model_group,
                    order.deployment_orders,
                    order.current_target,
                );
                Next::Ordered(orders, tail)
            }
        }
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
