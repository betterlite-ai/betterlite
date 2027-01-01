use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::kinds::joins_adaptive_routing;
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};

// upsert_deployment runs the adaptive pass only when the new or the replaced deployment takes part in it
pub(super) fn participates(
    published: &DeploymentCatalog,
    spec: &DeploymentSpec,
    replaced: Option<&usize>,
) -> bool {
    let previous = replaced.and_then(|index| published.models.get(*index));
    [Some(spec), previous].into_iter().flatten().any(|row| {
        joins_adaptive_routing(
            &row.litellm_params,
            |model| match classify_strategy_router_model(model) {
                Some(StrategyRouterKind::Adaptive) => Some("adaptive"),
                Some(StrategyRouterKind::Complexity) => Some("complexity"),
                Some(StrategyRouterKind::Semantic | StrategyRouterKind::Quality) | None => None,
            },
        )
    })
}
