mod walk;
mod weighted;

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::OrderedDeployment;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::engine::{FailedHop, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::{
    FallbackFailure, FallbackSuccessor, FallbackTarget as PolicyTarget, MetadataBucket,
    OrderExternal, OrderFallbacks, OrdinaryFallbacks, SuccessorRequest, TargetSource,
};
use betterlite_router::fallback_categories::decide::decide;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request, get_pre_routing_selection,
};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_predicates::JsonMap;
use betterlite_sdk::router_completion::types::RouterError;

use super::chains::{ChainState, ParsedChains, resolve};
use super::errors::{EXCLUDED_IDS, integer, object, text};
use super::fallback_support::{fallback_error, provider_failure};
use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::router::ProxyRouter;

pub(super) struct Successors {
    pub(super) pending: Arc<Mutex<Option<RouterError>>>,
    pub(super) returned: Option<RouterError>,
    pub(super) weighted: Option<Arc<dyn RouteServices>>,
    pub(super) chains: Arc<ParsedChains>,
    pub(super) router: Arc<ProxyRouter>,
    pub(super) snapshot: Arc<DeploymentCatalog>,
}

// the targets common_utils hands run_async_fallback, owned so the walk can borrow the request again
enum Next {
    Stop,
    Ordinary(Vec<FallbackTarget>),
    Order(Vec<FallbackTarget>),
    Weighted(Vec<FallbackTarget>),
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
    fn begin_failure(&mut self) -> Option<RouterError> {
        self.returned = None;
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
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

    fn deployments(
        &self,
        group: &str,
        request: &JsonMap,
        indexes: &RouterIndexes,
    ) -> Result<Vec<DeploymentSpec>, FallbackError> {
        let metadata = object(request, "metadata");
        let team_id = text(&metadata, "user_api_key_team_id");
        let queries = self.router.catalog_queries(&self.snapshot, indexes);
        queries
            .lookup
            .get_model_list(Some(group), team_id)
            .map_err(|error| {
                FallbackError::Provider(Box::new(provider_failure(RouterError::from(
                    error.to_string(),
                ))))
            })
    }

    async fn next(
        &self,
        failed: &mut FailedHop<'_>,
        walk: &Walk<'_, '_>,
    ) -> Result<Next, FallbackError> {
        let state = request_metadata(failed.request);
        let group = failed.group.as_deref();
        let lookup = fallback_lookup_groups(&state, group);
        let resolved = self.resolved(&lookup, walk);
        let order_group = get_pre_routing_selection(&state)
            .or(group)
            .unwrap_or_default();
        let indexes = self.router.indexes_snapshot();
        let deployments = self.deployments(order_group, failed.request, &indexes)?;
        let levels: Vec<_> = deployments.iter().map(OrderedDeployment::order).collect();
        let pool = weighted::Pool::load(self, failed, &indexes, &deployments).await;
        let class = failed.error.class();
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
            weighted_failover: pool.plan(failed, self.weighted.is_some()),
            context_window: resolved.window.chain(),
            content_policy: resolved.policy.chain(),
            ordinary: resolved.ordinary(),
        };
        let decision = decide(&request);
        failed.request.shift_remove(EXCLUDED_IDS);
        self.targets_for(decision, &resolved, failed.request, pool.bucket)
    }

    fn targets_for(
        &self,
        decision: FallbackSuccessor,
        resolved: &Resolved<'_>,
        request: &mut JsonMap,
        bucket: MetadataBucket,
    ) -> Result<Next, FallbackError> {
        let targets = match decision {
            FallbackSuccessor::Stop(_) => return Ok(Next::Stop),
            FallbackSuccessor::RunWeightedFailover {
                targets,
                excluded_deployment_ids,
            } => {
                let retry = weighted::targets(request, bucket, targets, excluded_deployment_ids);
                return Ok(Next::Weighted(retry));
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
                return Ok(Next::Order(run));
            }
        };
        Ok(Next::Ordinary(targets))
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
