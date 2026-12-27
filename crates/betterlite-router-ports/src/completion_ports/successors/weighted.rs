use betterlite_config::sections::fallback_plans::chains::{FallbackTarget, ParameterizedTarget};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::RoutingStrategy;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::engine::FailedHop;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_categories::contracts::{
    FallbackTarget as PolicyTarget, MetadataBucket, WeightedFailover,
};
use betterlite_router::router_core::candidates::deployment_ids;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::weighted_failover::FailoverInputs;
use indexmap::IndexMap;

use super::Successors;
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
        let strategy = match indexes.routing_groups.strategy_for(group) {
            Some(strategy) => strategy.wire_name(),
            None => match walk.router.settings.routing_strategy {
                None | Some(RoutingStrategy::SimpleShuffle) => "simple-shuffle",
                Some(_) => "",
            },
        };
        let mut pool = Self {
            ids: Vec::new(),
            cooling: Vec::new(),
            prior: Vec::new(),
            strategy,
            bucket,
        };
        if let (Some(services), FallbackError::Provider(failure), "simple-shuffle") =
            (&walk.weighted, &failed.error, strategy)
            && failure.deployment_id.is_some()
        {
            pool.prior = skipped_ids(&object(failed.request, bucket.key()), PRIOR);
            pool.ids = deployment_ids(deployments);
            pool.cooling = services.cooling_deployments(&pool.ids).await;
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

// The metadata records the whole history. Only the same-group target receives the selection filter.
pub(super) fn targets(
    request: &mut JsonMap,
    bucket: MetadataBucket,
    targets: Vec<PolicyTarget>,
    excluded: Vec<String>,
) -> Vec<FallbackTarget> {
    let mut metadata = object(request, bucket.key());
    let history = excluded.into_iter().map(Json::Text).collect();
    metadata.insert(PRIOR.to_owned(), Json::List(history));
    request.insert(bucket.key().to_owned(), Json::Object(metadata));
    targets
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
        .collect()
}
