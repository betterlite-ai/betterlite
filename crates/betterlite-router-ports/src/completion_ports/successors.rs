mod walk;
mod weighted;

use std::collections::BTreeMap;
use std::ptr::from_ref;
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
    FallbackFailure, FallbackSuccessor, FallbackTarget as PolicyTarget, MetadataBucket,
    OrderExternal, OrderFallbacks, OrdinaryFallbacks, SuccessorRequest, TargetSource,
};
use betterlite_router::fallback_categories::decide::decide;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request, get_pre_routing_selection,
};
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_sdk::router_completion::types::RouterError;

use super::chains::{ChainState, NestedChains, ParsedChains, Targets, client_targets, resolve};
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
    nested: NestedChains,
}

enum Next {
    Stop,
    Run(Targets),
    Ordered(Vec<FallbackTarget>, Targets),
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

impl Successors {
    pub(super) fn new(
        source: Arc<Source>,
        errors: Arc<Mutex<WalkErrors>>,
        applied: &AppliedSettings,
    ) -> Self {
        let weighted = applied
            .enable_weighted_failover
            .unwrap_or_else(|| source.services.weighted_failover());
        let targets = if source.chains.client_format {
            client_targets(source.chains.fallbacks.as_deref())
        } else {
            Arc::default()
        };
        Self {
            source,
            errors,
            returned: None,
            weighted,
            client_targets: targets,
            nested: NestedChains::default(),
            groups: BTreeMap::new(),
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
        let lookup = fallback_lookup_groups(&state, group);
        let (chains, client) =
            self.nested
                .for_hop(&self.source, &self.client_targets, failed, walk)?;
        let resolved = Self::resolved(&chains, &lookup, walk);
        let selected = get_pre_routing_selection(&state);
        let order_group = selected.or(group).unwrap_or_default();
        let indexes = self.source.router.indexes_snapshot();
        let deployments = self.deployments(order_group, failed.request, &indexes)?;
        let levels: Vec<_> = deployments.iter().map(OrderedDeployment::order).collect();
        let pool = weighted::Pool::load(self, failed, &indexes, &deployments).await;
        let class = failed.error.class();
        let request = SuccessorRequest {
            failure: failure_of(&class),
            original_model_group: group,
            disable_fallbacks: fallbacks_disabled_for_request(&state, chains.disabled),
            guardrail_intervention: matches!(class, ErrorClass::GuardrailRaised(_)),
            order: OrderFallbacks {
                model_group: order_group,
                deployment_orders: &levels,
                current_target: failed.request.get("_target_order").and_then(integer),
                external: resolved.external(),
            },
            weighted_failover: pool.plan(failed, self.weighted),
            context_window: resolved.window.chain(),
            content_policy: resolved.policy.chain(),
            ordinary: resolved.ordinary(),
        };
        let decision = decide(&request);
        failed.request.shift_remove(EXCLUDED_IDS);
        self.targets_for((decision, pool.bucket), &resolved, failed.request, client)
    }

    fn targets_for(
        &mut self,
        (decision, bucket): (FallbackSuccessor, MetadataBucket),
        resolved: &Resolved<'_>,
        request: &mut JsonMap,
        client: Targets,
    ) -> Result<Next, FallbackError> {
        match decision {
            FallbackSuccessor::Stop(_) => Ok(Next::Stop),
            FallbackSuccessor::RunWeightedFailover {
                targets,
                excluded_deployment_ids,
            } => Ok(weighted::targets(
                request,
                bucket,
                targets,
                excluded_deployment_ids,
            )),
            FallbackSuccessor::RunClientFallbacks => Ok(Next::Run(client)),
            FallbackSuccessor::RunTargets { source, .. } => {
                Ok(Next::Run(self.shared(resolved.source(source))))
            }
            FallbackSuccessor::RunOrder {
                targets,
                client_fallbacks_after,
            } => {
                let tail = if client_fallbacks_after {
                    client
                } else {
                    self.shared(&resolved.ordinary)
                };
                Ok(Next::Ordered(order_targets(&targets)?, tail))
            }
        }
    }

    pub(super) fn shared(&mut self, state: &ChainState<'_>) -> Targets {
        let ChainState::Resolved(found) = state else {
            return Arc::default();
        };
        let Some(first) = state.targets().first() else {
            return Arc::default();
        };
        // A resolved group supplies its entire list. The source and nested cache keep addresses stable.
        let key = from_ref(*first).addr();
        let cached = self
            .groups
            .entry(key)
            .or_insert_with(|| found.targets.iter().copied().cloned().collect());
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
