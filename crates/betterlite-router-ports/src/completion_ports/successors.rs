use std::ptr::addr_eq;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::OrderedDeployment;
use betterlite_router::fallback_attempts::engine::attempts::run_async_fallback;
use betterlite_router::fallback_attempts::engine::{ChainHop, FailedHop, FallbackSuccessors, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::{
    FallbackFailure, FallbackSuccessor, FallbackTarget as PolicyTarget, MetadataBucket,
    OrderExternal, OrderFallbacks, OrdinaryFallbacks, SuccessorRequest, TargetSource,
    WeightedFailover,
};
use betterlite_router::fallback_categories::decide::decide;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request, get_pre_routing_selection,
};
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::weighted_failover::FailoverInputs;
use betterlite_sdk::router_completion::types::RouterError;
use rand::Rng;

use super::chains::{ChainState, resolve};
use super::errors::{integer, text};
use super::fallback_helpers::{Source, retain_failure};
use super::fallback_support::provider_failure;
use crate::call_ports::fallbacks::WalkErrors;

type Targets<'walk> = Arc<[&'walk FallbackTarget]>;

pub(super) struct Successors<'walk, 'plan> {
    pub(super) source: &'plan Source,
    pub(super) errors: Arc<Mutex<WalkErrors>>,
    pub(super) client_targets: &'walk Targets<'plan>,
    pub(super) groups: &'walk mut Vec<Targets<'plan>>,
}

enum Next<'walk> {
    Stop,
    Run(Targets<'walk>),
    Ordered(Vec<FallbackTarget>, Targets<'walk>),
    WeightedFailover,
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

    // the external fallbacks an order walk appends: client fallbacks as given, a group chain as it resolved
    fn external(&self) -> OrderExternal<'_> {
        if self.client {
            return OrderExternal::ClientFallbacks;
        }
        match self.ordinary {
            ChainState::Resolved(_) => OrderExternal::Targets(self.ordinary.decided()),
            ChainState::Absent | ChainState::Unresolved => OrderExternal::Absent,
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

impl<'walk> Successors<'_, 'walk> {
    fn resolved(&self, lookup: &[&str], walk: &Walk<'_, '_>) -> Resolved<'walk> {
        let chains = &self.source.chains;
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

    fn order_levels(
        &self,
        group: &str,
        request: &JsonMap,
    ) -> Result<Vec<Option<i64>>, FallbackError> {
        let team_id = if let Some(Json::Object(metadata)) = request.get("metadata") {
            text(metadata, "user_api_key_team_id")
        } else {
            None
        };
        let queries = self.source.router.catalog_queries(&self.source.snapshot);
        let deployments = queries
            .lookup
            .get_model_list(Some(group), team_id)
            .map_err(|error| {
                FallbackError::Provider(Box::new(provider_failure(RouterError::from(
                    error.to_string(),
                ))))
            })?;
        Ok(deployments.iter().map(OrderedDeployment::order).collect())
    }

    fn next(
        &mut self,
        failed: &FailedHop<'_>,
        walk: &Walk<'_, '_>,
    ) -> Result<Next<'walk>, FallbackError> {
        let state = request_metadata(failed.request);
        let group = failed.group.as_deref();
        let lookup = fallback_lookup_groups(&state, group);
        let resolved = self.resolved(&lookup, walk);
        let order_group = get_pre_routing_selection(&state)
            .or(group)
            .unwrap_or_default();
        let levels = self.order_levels(order_group, failed.request)?;
        let class = failed.error.class();
        let request = SuccessorRequest {
            failure: failure_of(&class),
            original_model_group: group,
            disable_fallbacks: fallbacks_disabled_for_request(&state, self.source.chains.disabled),
            guardrail_intervention: matches!(class, ErrorClass::GuardrailRaised(_)),
            order: OrderFallbacks {
                model_group: order_group,
                deployment_orders: &levels,
                current_target: failed.request.get("_target_order").and_then(integer),
                external: resolved.external(),
            },
            weighted_failover: weighted_failover_off(),
            context_window: resolved.window.chain(),
            content_policy: resolved.policy.chain(),
            ordinary: resolved.ordinary(),
        };
        self.targets_for(decide(&request), &resolved)
    }

    fn targets_for(
        &mut self,
        decision: FallbackSuccessor,
        resolved: &Resolved<'walk>,
    ) -> Result<Next<'walk>, FallbackError> {
        match decision {
            FallbackSuccessor::Stop(_) => Ok(Next::Stop),
            FallbackSuccessor::RunWeightedFailover { .. } => Ok(Next::WeightedFailover),
            FallbackSuccessor::RunClientFallbacks => Ok(Next::Run(Arc::clone(self.client_targets))),
            FallbackSuccessor::RunTargets { source, .. } => {
                Ok(Next::Run(self.shared(resolved.source(source))))
            }
            FallbackSuccessor::RunOrder {
                targets,
                client_fallbacks_after,
            } => {
                let tail = if client_fallbacks_after {
                    Arc::clone(self.client_targets)
                } else {
                    self.shared(&resolved.ordinary)
                };
                Ok(Next::Ordered(order_targets(&targets)?, tail))
            }
        }
    }

    fn shared(&mut self, state: &ChainState<'walk>) -> Targets<'walk> {
        let ChainState::Resolved(found) = state else {
            return Arc::default();
        };
        let Some(first) = state.targets().first() else {
            return Arc::default();
        };
        // A group resolves to the entire list in the immutable request plan.
        if let Some(group) = self
            .groups
            .iter()
            .find(|list| list.first().is_some_and(|target| addr_eq(*target, *first)))
        {
            return Arc::clone(group);
        }
        let targets = Targets::from(found.targets.as_slice());
        self.groups.push(Arc::clone(&targets));
        targets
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

// enable_weighted_failover stays off: a failed hop reaches the walk without the deployment id the planner excludes
const fn weighted_failover_off() -> WeightedFailover<'static> {
    WeightedFailover {
        enabled: false,
        inputs: FailoverInputs {
            strategy: "",
            failed_deployment_id: None,
            model_group: "",
            deployment_ids: &[],
            cooldown_ids: &[],
        },
        metadata_key: MetadataBucket::Metadata,
        prior_excluded_ids: &[],
    }
}

// {"model": order_model_group, "_target_order": o} for each order level above the one already tried
fn order_targets(targets: &[PolicyTarget]) -> Result<Vec<FallbackTarget>, FallbackError> {
    let mut run = Vec::new();
    for target in targets {
        let Some(level) = target.target_order else {
            continue;
        };
        let mut fields = JsonMap::new();
        fields.insert(String::from("model"), Json::Text(target.model.clone()));
        let order = Json::Number(serde_json::Number::from(level));
        fields.insert(String::from("_target_order"), order);
        let entry = serde_json::to_string(&Json::Object(fields))
            .and_then(|encoded| serde_json::from_str::<FallbackTarget>(&encoded))
            .map_err(|error| {
                FallbackError::Provider(Box::new(provider_failure(RouterError::from(error))))
            })?;
        run.push(entry);
    }
    Ok(run)
}

fn walk_targets<'hop>(
    ordered: &'hop [FallbackTarget],
    shared: &'hop [&'hop FallbackTarget],
) -> Box<dyn Iterator<Item = &'hop FallbackTarget> + Send + 'hop> {
    if ordered.is_empty() {
        return Box::new(shared.iter().copied());
    }
    Box::new(ordered.iter().chain(shared.iter().copied()))
}

#[async_trait]
impl FallbackSuccessors for Successors<'_, '_> {
    async fn fallback_after_failure<S, R>(
        &mut self,
        source: &mut S,
        walk: &mut Walk<'_, '_>,
        mut failed: FailedHop<'_>,
        random: &mut R,
    ) -> Result<Response, FallbackError>
    where
        S: HopSource + Send,
        R: Rng + Send,
    {
        let decision = self.next(&failed, walk);
        let retain = matches!(&decision, Ok(Next::Run(_)));
        let was_retaining = self.source.select(&self.errors, &failed.error, retain);
        let (targets, shared) = match decision? {
            Next::Stop => return Err(failed.error),
            Next::WeightedFailover => {
                return Err(FallbackError::Unsupported {
                    feature: "weighted failover",
                });
            }
            Next::Run(shared) => (Vec::new(), shared),
            Next::Ordered(targets, shared) => (targets, shared),
        };
        let original = retain.then(|| retain_failure(&mut failed.error));
        let chain = walk_targets(&targets, &shared);
        let hop = ChainHop { failed, chain };
        let result = run_async_fallback(source, self, hop, walk, random).await;
        WalkErrors::finish_chain(&self.errors, result, original, was_retaining)
    }
}
