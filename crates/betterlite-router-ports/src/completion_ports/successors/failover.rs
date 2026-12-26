use betterlite_config::sections::fallback_plans::chains::{FallbackTarget, ParameterizedTarget};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::engine::attempts::run_async_fallback;
use betterlite_router::fallback_attempts::engine::{ChainHop, FailedHop, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_categories::contracts::{
    FallbackTarget as PolicyTarget, MetadataBucket, WeightedFailover,
};
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_retries::attempt::ProviderFailure;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::weighted_failover::{
    EXCLUDED_DEPLOYMENT_IDS, FAILOVER_EXCLUDED_IDS, FailoverInputs,
};
use indexmap::IndexMap;
use rand::Rng;

use super::{Successors, stamp_attempted};
use crate::completion_ports::routing_helpers::listed_ids;

// What _maybe_run_weighted_failover reads, owned so the successor request can borrow it.
pub(super) struct FailoverParts {
    enabled: bool,
    strategy: RoutingStrategy,
    bucket: MetadataBucket,
    deployment_ids: Vec<String>,
    cooldown_ids: Vec<String>,
    prior: Vec<String>,
}

impl FailoverParts {
    pub(super) fn request<'plan>(
        &'plan self,
        failed: &'plan FailedHop<'_>,
    ) -> WeightedFailover<'plan> {
        WeightedFailover {
            enabled: self.enabled,
            inputs: FailoverInputs {
                strategy: self.strategy.wire_name(),
                failed_deployment_id: provider_of(&failed.error)
                    .and_then(|failure| failure.deployment_id.as_deref()),
                model_group: failed.group.as_deref().unwrap_or_default(),
                deployment_ids: &self.deployment_ids,
                cooldown_ids: &self.cooldown_ids,
            },
            metadata_key: self.bucket,
            prior_excluded_ids: &self.prior,
        }
    }
}

// The failed hop and the in-group entry its weighted failover walks.
pub(super) struct FailoverHop<'request> {
    pub(super) failed: FailedHop<'request>,
    pub(super) target: PolicyTarget,
}

// The re-pick's answer, or the original failure the regular fallbacks take over.
pub(super) enum Failover<'request> {
    Answered(Response),
    Regular(FailedHop<'request>),
}

// enable_weighted_failover as update_settings left it, and _get_routing_context's strategy for the failed group
pub(super) fn parts(
    successors: &Successors,
    failed: &FailedHop<'_>,
    deployments: &[DeploymentSpec],
    cooling: &[String],
    may_fail_over: bool,
) -> FailoverParts {
    let bucket = metadata_bucket(failed.request);
    let prior = prior_exclusions(failed.request, bucket);
    let applied = successors.router.applied_settings();
    let indexes = successors.router.indexes_snapshot();
    let group = failed.group.as_deref().unwrap_or_default();
    let ids = deployments.iter().filter_map(DeploymentSpec::id);
    FailoverParts {
        enabled: may_fail_over && applied.enable_weighted_failover == Some(true) && prior.is_some(),
        strategy: indexes
            .routing_groups
            .routing_strategy(group)
            .unwrap_or(successors.strategy),
        bucket,
        deployment_ids: ids.map(str::to_owned).collect(),
        cooldown_ids: cooling.to_vec(),
        prior: prior.unwrap_or_default(),
    }
}

// _maybe_run_weighted_failover: an API, timeout or no-deployment failure of the re-pick hands the original failure on
pub(super) async fn run<'request, S, R>(
    successors: &mut Successors,
    source: &mut S,
    walk: &mut Walk<'_, '_>,
    hop: FailoverHop<'request>,
    random: &mut R,
) -> Result<Failover<'request>, FallbackError>
where
    S: HopSource + Send,
    R: Rng + Send,
{
    let FailoverHop { failed, target } = hop;
    let Some(copy) = provider_of(&failed.error).cloned() else {
        return Err(failed.error);
    };
    record_exclusions(failed.request, &target.excluded_deployment_ids);
    stamp_attempted(failed.request, walk, failed.group.as_deref());
    let entry = failover_target(target);
    let chain = [&entry];
    let attempt = FailedHop {
        request: &mut *failed.request,
        error: FallbackError::Provider(Box::new(copy)),
        group: failed.group.clone(),
        depth: failed.depth,
        max_fallbacks: failed.max_fallbacks,
        include_fallback_errors: failed.include_fallback_errors,
    };
    let walked = ChainHop {
        failed: attempt,
        chain: &chain,
    };
    match run_async_fallback(source, successors, walked, walk, random).await {
        Ok(response) => Ok(Failover::Answered(response)),
        Err(FallbackError::Provider(_) | FallbackError::Routing(_) | FallbackError::Timeout(_)) => {
            Ok(Failover::Regular(failed))
        }
        Err(other) => Err(other),
    }
}

// only a provider failure names the deployment a weighted failover excludes
fn provider_of(error: &FallbackError) -> Option<&ProviderFailure> {
    match error {
        FallbackError::Provider(failure) => Some(failure.as_ref()),
        FallbackError::Routing(_)
        | FallbackError::Timeout(_)
        | FallbackError::Backoff { .. }
        | FallbackError::InvalidField { .. }
        | FallbackError::Unsupported { .. } => None,
    }
}

// get_metadata_variable_name_from_kwargs: the newer bucket whenever the request sent one
fn metadata_bucket(request: &JsonMap) -> MetadataBucket {
    if request.contains_key(MetadataBucket::LitellmMetadata.key()) {
        MetadataBucket::LitellmMetadata
    } else {
        MetadataBucket::Metadata
    }
}

// the exclusions earlier hops recorded; a bucket that is not a dict plans no failover, as LiteLLM's isinstance check does
fn prior_exclusions(request: &JsonMap, bucket: MetadataBucket) -> Option<Vec<String>> {
    match request.get(bucket.key()) {
        None | Some(Json::Null) => Some(Vec::new()),
        Some(Json::Object(fields)) => Some(listed_ids(fields, FAILOVER_EXCLUDED_IDS)),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => None,
    }
}

// meta["_failover_excluded_ids"] on the caller's request, which the re-pick and every later planner start from
fn record_exclusions(request: &mut JsonMap, excluded: &[String]) {
    let bucket = metadata_bucket(request);
    let listed = excluded.iter().cloned().map(Json::Text).collect();
    let entry = request.entry(bucket.key().to_owned()).or_insert(Json::Null);
    if matches!(entry, Json::Null) {
        *entry = Json::Object(JsonMap::new());
    }
    if let Json::Object(fields) = entry {
        fields.insert(FAILOVER_EXCLUDED_IDS.to_owned(), Json::List(listed));
    }
}

// {"model": original_model_group, "_excluded_deployment_ids": [...]}, the one entry the re-pick walks
fn failover_target(target: PolicyTarget) -> FallbackTarget {
    let ids = target
        .excluded_deployment_ids
        .into_iter()
        .map(JsonValue::String);
    FallbackTarget::Parameters(ParameterizedTarget {
        model: target.model,
        parameters: IndexMap::from([(
            EXCLUDED_DEPLOYMENT_IDS.to_owned(),
            JsonValue::Array(ids.collect()),
        )]),
    })
}
