use std::sync::Arc;

use betterlite_config::sections::fallback_plans::chains::{FallbackTarget, ParameterizedTarget};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::RoutingStrategy;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::engine::{FailedHop, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::{
    FallbackSuccessor, FallbackTarget as PolicyTarget, MetadataBucket, WeightedFailover,
};
use betterlite_router::fallback_plans::groups::fallback_lookup_groups;
use betterlite_router::router_core::candidates::deployment_ids;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::no_deployment::NoDeploymentType;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::static_eligibility::error::EligibilityError;
use betterlite_router::static_eligibility::rpm::RateLimited;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as DispatchStrategy;
use betterlite_router::weighted_failover::FailoverInputs;
use indexmap::IndexMap;

use super::{Next, Successors, Targets};
use crate::completion_ports::errors::{EXCLUDED_IDS, object};
use crate::completion_ports::routing_helpers::skipped_ids;
use crate::proxy_router::indexes::RouterIndexes;

const PRIOR: &str = "_failover_excluded_ids";

// The failed hop's candidates and exclusions, retained while the category planner borrows them.
pub(super) struct Pool {
    ids: Vec<String>,
    cooling: Vec<String>,
    prior: Vec<String>,
    strategy: &'static str,
    pub(super) bucket: MetadataBucket,
}

impl Pool {
    pub(super) async fn load(
        walk: &Successors,
        failed: &FailedHop<'_>,
        indexes: &RouterIndexes,
        deployments: &[DeploymentSpec],
    ) -> Self {
        let bucket = if failed.request.contains_key("litellm_metadata") {
            MetadataBucket::LitellmMetadata
        } else {
            MetadataBucket::Metadata
        };
        let group = failed.group.as_deref().unwrap_or_default();
        let strategy = indexes.routing_groups.strategy_for(group).map_or_else(
            || configured_strategy(walk.source.router.settings.routing_strategy),
            DispatchStrategy::wire_name,
        );
        let mut pool = Self {
            ids: Vec::new(),
            cooling: Vec::new(),
            prior: Vec::new(),
            strategy,
            bucket,
        };
        if walk.weighted
            && strategy == "simple-shuffle"
            && let FallbackError::Provider(failure) = &failed.error
            && failure.deployment_id.is_some()
        {
            pool.prior = skipped_ids(&object(failed.request, bucket.key()), PRIOR);
            pool.ids = deployment_ids(deployments);
            pool.cooling = walk.source.services.cooling_deployments(&pool.ids).await;
        }
        pool
    }

    pub(super) fn plan<'pool>(
        &'pool self,
        failed: &'pool FailedHop<'_>,
        enabled: bool,
    ) -> WeightedFailover<'pool> {
        let failed_deployment_id = if let FallbackError::Provider(failure) = &failed.error {
            failure.deployment_id.as_deref()
        } else {
            None
        };
        WeightedFailover {
            enabled,
            inputs: FailoverInputs {
                strategy: self.strategy,
                failed_deployment_id,
                model_group: failed.group.as_deref().unwrap_or_default(),
                deployment_ids: &self.ids,
                cooldown_ids: &self.cooling,
            },
            metadata_key: self.bucket,
            prior_excluded_ids: &self.prior,
        }
    }
}

// The recursive walk shares the request, but each hop owns its exclusion history.
pub(super) struct Exclusions {
    bucket: MetadataBucket,
    history: Vec<Json>,
}

impl Exclusions {
    pub(super) fn restore(self, request: &mut JsonMap) {
        if let Some(Json::Object(metadata)) = request.get_mut(self.bucket.key()) {
            metadata.insert(PRIOR.to_owned(), Json::List(self.history));
        }
    }
}

// The metadata records the whole history. Only the same-group target receives the selection filter.
pub(super) fn targets(
    request: &mut JsonMap,
    bucket: MetadataBucket,
    targets: Vec<PolicyTarget>,
    excluded: Vec<String>,
) -> Next {
    let mut metadata = object(request, bucket.key());
    let history: Vec<_> = excluded.into_iter().map(Json::Text).collect();
    metadata.insert(PRIOR.to_owned(), Json::List(history.clone()));
    request.insert(bucket.key().to_owned(), Json::Object(metadata));
    let retry = targets
        .into_iter()
        .map(|target| {
            let ids = target
                .excluded_deployment_ids
                .into_iter()
                .map(JsonValue::String)
                .collect();
            FallbackTarget::Parameters(ParameterizedTarget {
                model: target.model,
                parameters: IndexMap::from([(EXCLUDED_IDS.to_owned(), JsonValue::Array(ids))]),
            })
        })
        .collect();
    Next::Weighted(retry, Exclusions { bucket, history })
}

// Only simple-shuffle participates in weighted failover.
const fn configured_strategy(strategy: Option<RoutingStrategy>) -> &'static str {
    match strategy {
        None | Some(RoutingStrategy::SimpleShuffle) => "simple-shuffle",
        Some(RoutingStrategy::LeastBusy) => "least-busy",
        Some(RoutingStrategy::UsageBasedRouting) => "usage-based-routing",
        Some(RoutingStrategy::LatencyBasedRouting) => "latency-based-routing",
        Some(RoutingStrategy::CostBasedRouting) => "cost-based-routing",
        Some(RoutingStrategy::UsageBasedRoutingV2) => "usage-based-routing-v2",
        Some(RoutingStrategy::ProviderBudgetRouting) => "provider-budget-routing",
        Some(RoutingStrategy::Lar1) => "lar1",
    }
}

// The SDK maps router rate limits to plain exceptions. Only the basic RPM error lacks a type.
fn provider_error(class: &ErrorClass) -> bool {
    match class {
        ErrorClass::Unclassified(context) => {
            let kind = context.body_type.as_deref();
            let basic = RateLimited {
                model: String::new(),
            };
            kind == Some(NoDeploymentType::AllInCooldown.wire_name())
                || kind == Some(NoDeploymentType::RateLimit.wire_name())
                || context.message == basic.to_string()
        }
        ErrorClass::BudgetExceeded(_) | ErrorClass::GuardrailRaised(_) => false,
        ErrorClass::Authentication(_)
        | ErrorClass::NotFound(_)
        | ErrorClass::PermissionDenied(_)
        | ErrorClass::BadRequest(_)
        | ErrorClass::UnprocessableEntity(_)
        | ErrorClass::Timeout(_)
        | ErrorClass::RateLimit(_)
        | ErrorClass::ContextWindowExceeded(_)
        | ErrorClass::ContentPolicyViolation(_)
        | ErrorClass::ServiceUnavailable(_)
        | ErrorClass::BadGateway(_)
        | ErrorClass::InternalServer(_)
        | ErrorClass::Api(_)
        | ErrorClass::ApiConnection(_)
        | ErrorClass::ApiResponseValidation(_)
        | ErrorClass::JsonSchemaValidation(_)
        | ErrorClass::UnsupportedParams(_)
        | ErrorClass::MidStreamFallback(_) => true,
    }
}

// A weighted retry at the limit rethrows this error before dispatch can replace its details.
pub(super) fn stops_at_limit(failed: &FailedHop<'_>, decision: &FallbackSuccessor) -> bool {
    failed.depth >= failed.max_fallbacks
        && matches!(decision, FallbackSuccessor::RunWeightedFailover { .. })
        && !expected(&failed.error)
}

pub(super) fn expected(error: &FallbackError) -> bool {
    match error {
        FallbackError::Provider(failure) => provider_error(&failure.error),
        FallbackError::Routing(routing) => matches!(
            routing.as_ref(),
            RoutingError::NoDeployment(_)
                | RoutingError::Eligibility(EligibilityError::RateLimited(_))
        ),
        FallbackError::InvalidField { .. }
        | FallbackError::Timeout(_)
        | FallbackError::Unsupported { .. }
        | FallbackError::Backoff { .. } => false,
    }
}

// A nested retry may have used targets from the carried attempt set.
pub(super) fn ordinary(
    successors: &Successors,
    failed: &FailedHop<'_>,
    walk: &Walk<'_, '_>,
) -> Targets {
    let chains = &successors.source.chains;
    if chains.client_format {
        return Arc::clone(&successors.client_targets);
    }
    let metadata = request_metadata(failed.request);
    let lookup = fallback_lookup_groups(&metadata, failed.group.as_deref());
    let resolved = Successors::resolved(chains, &lookup, walk);
    resolved.ordinary.targets()
}
