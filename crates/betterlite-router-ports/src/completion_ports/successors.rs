use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::OrderedDeployment;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::engine::attempts::run_async_fallback;
use betterlite_router::fallback_attempts::engine::{ChainHop, FailedHop, FallbackSuccessors, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::{
    FallbackFailure, FallbackSuccessor, FallbackTarget as PolicyTarget, OrderExternal,
    OrderFallbacks, OrdinaryFallbacks, SuccessorRequest, TargetSource,
};
use betterlite_router::fallback_categories::decide::decide;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request, get_pre_routing_selection,
};
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::RouterError;
use rand::Rng;

use self::failover::{Failover, FailoverHop};
use super::chains::{ChainState, ParsedChains, resolve};
use super::errors::{integer, object, text};
use super::fallback_support::provider_failure;
use crate::proxy_router::router::ProxyRouter;

mod failover;

pub(super) struct Successors {
    pub(super) chains: Arc<ParsedChains>,
    pub(super) router: Arc<ProxyRouter>,
    pub(super) snapshot: Arc<DeploymentCatalog>,
    // the cooldown list _maybe_run_weighted_failover leaves out of the group's remaining deployments
    pub(super) services: Arc<dyn RouteServices>,
    pub(super) strategy: RoutingStrategy,
}

// the targets common_utils hands run_async_fallback, owned so the walk can borrow the request again
enum Next {
    Stop,
    Run(Vec<FallbackTarget>),
    WeightedFailover(PolicyTarget),
}

struct Resolved<'chain> {
    window: ChainState<'chain>,
    policy: ChainState<'chain>,
    ordinary: ChainState<'chain>,
    client: bool,
}

impl Resolved<'_> {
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

    const fn source(&self, source: TargetSource) -> &ChainState<'_> {
        match source {
            TargetSource::ContextWindow => &self.window,
            TargetSource::ContentPolicy => &self.policy,
            TargetSource::Ordinary => &self.ordinary,
        }
    }
}

impl Successors {
    fn resolved(&self, lookup: &[&str], walk: &Walk<'_, '_>) -> Resolved<'_> {
        let names = walk.run.names;
        let attempted = &walk.state.attempted;
        let ordinary = if self.chains.client_format {
            ChainState::Absent
        } else {
            resolve(self.chains.fallbacks.as_deref(), lookup, names, attempted)
        };
        Resolved {
            window: resolve(
                self.chains.context_window.as_deref(),
                lookup,
                names,
                attempted,
            ),
            policy: resolve(
                self.chains.content_policy.as_deref(),
                lookup,
                names,
                attempted,
            ),
            ordinary,
            client: self.chains.client_format,
        }
    }

    // get_model_list for the order group, whose orders the order fallbacks read and whose ids a weighted failover re-picks among
    fn order_deployments(
        &self,
        group: &str,
        request: &JsonMap,
    ) -> Result<Vec<DeploymentSpec>, FallbackError> {
        let metadata = object(request, "metadata");
        let team_id = text(&metadata, "user_api_key_team_id");
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&self.snapshot, &indexes);
        queries
            .lookup
            .get_model_list(Some(group), team_id)
            .map_err(|error| {
                FallbackError::Provider(Box::new(provider_failure(RouterError::from(
                    error.to_string(),
                ))))
            })
    }

    fn next(
        &self,
        failed: &FailedHop<'_>,
        walk: &Walk<'_, '_>,
        cooling: &[String],
        may_fail_over: bool,
    ) -> Result<Next, FallbackError> {
        let state = request_metadata(failed.request);
        let group = failed.group.as_deref();
        let lookup = fallback_lookup_groups(&state, group);
        let resolved = self.resolved(&lookup, walk);
        let order_group = get_pre_routing_selection(&state)
            .or(group)
            .unwrap_or_default();
        let deployments = self.order_deployments(order_group, failed.request)?;
        let levels: Vec<Option<i64>> = deployments.iter().map(OrderedDeployment::order).collect();
        let class = failed.error.class();
        let parts = failover::parts(self, failed, &deployments, cooling, may_fail_over);
        let request = SuccessorRequest {
            failure: failure_of(&class),
            original_model_group: group,
            disable_fallbacks: fallbacks_disabled_for_request(&state, self.chains.disabled),
            guardrail_intervention: matches!(class, ErrorClass::GuardrailRaised(_)),
            order: OrderFallbacks {
                model_group: order_group,
                deployment_orders: &levels,
                current_target: failed.request.get("_target_order").and_then(integer),
                external: resolved.external(),
            },
            weighted_failover: parts.request(failed),
            context_window: resolved.window.chain(),
            content_policy: resolved.policy.chain(),
            ordinary: resolved.ordinary(),
        };
        self.targets_for(decide(&request), &resolved)
    }

    fn targets_for(
        &self,
        decision: FallbackSuccessor,
        resolved: &Resolved<'_>,
    ) -> Result<Next, FallbackError> {
        let targets = match decision {
            FallbackSuccessor::Stop(_) => return Ok(Next::Stop),
            FallbackSuccessor::RunWeightedFailover { targets, .. } => {
                let entry = targets.into_iter().next();
                return Ok(entry.map_or(Next::Stop, Next::WeightedFailover));
            }
            FallbackSuccessor::RunClientFallbacks => self.chains.client_targets(),
            FallbackSuccessor::RunTargets { source, .. } => {
                let chain = resolved.source(source).targets();
                chain.iter().copied().cloned().collect()
            }
            FallbackSuccessor::RunOrder {
                targets,
                client_fallbacks_after,
            } => {
                let mut run = order_targets(&targets)?;
                if client_fallbacks_after {
                    run.extend(self.chains.client_targets());
                } else {
                    run.extend(resolved.ordinary.targets().iter().copied().cloned());
                }
                run
            }
        };
        Ok(Next::Run(targets))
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

// attempted_targets: the keys this request already walked, which the next hop's content-policy gate reads
fn stamp_attempted(request: &mut JsonMap, walk: &Walk<'_, '_>, group: Option<&str>) {
    let mut keys = walk.state.attempted.keys.clone();
    let state = request_metadata(request);
    if let Some(failed) = get_pre_routing_selection(&state).or(group) {
        keys.insert(failed.to_owned());
    }
    let listed = keys.into_iter().map(Json::Text).collect();
    request.insert(String::from(ATTEMPTED_TARGETS), Json::List(listed));
}

#[async_trait]
impl FallbackSuccessors for Successors {
    async fn fallback_after_failure<S, R>(
        &mut self,
        source: &mut S,
        walk: &mut Walk<'_, '_>,
        failed: FailedHop<'_>,
        random: &mut R,
    ) -> Result<Response, FallbackError>
    where
        S: HopSource + Send,
        R: Rng + Send,
    {
        let cooling = self.services.cooldown_list();
        let (walked, targets) = match self.next(&failed, walk, &cooling, true)? {
            Next::Stop => return Err(failed.error),
            Next::Run(targets) => (failed, targets),
            Next::WeightedFailover(target) => {
                let planned = FailoverHop { failed, target };
                let regular = match failover::run(self, source, walk, planned, random).await? {
                    Failover::Answered(response) => return Ok(response),
                    Failover::Regular(original) => original,
                };
                // a failed re-pick goes on to the regular fallbacks, which plan no second failover
                match self.next(&regular, walk, &cooling, false)? {
                    Next::Run(chain) => (regular, chain),
                    Next::Stop | Next::WeightedFailover(_) => return Err(regular.error),
                }
            }
        };
        stamp_attempted(walked.request, walk, walked.group.as_deref());
        let chain: Vec<&FallbackTarget> = targets.iter().collect();
        let hop = ChainHop {
            failed: walked,
            chain: &chain,
        };
        run_async_fallback(source, self, hop, walk, random).await
    }
}
