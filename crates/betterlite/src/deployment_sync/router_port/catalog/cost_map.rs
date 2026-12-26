use betterlite_models::model_registration::ModelRegistry;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use super::CatalogEditOutcome;

// register_model updates litellm.model_cost in place, so an upsert that added or changed a deployment rebuilds the router's map before the live snapshot swaps.
pub(super) fn refresh_live_cost(
    router: &ProxyRouter,
    registry: &ModelRegistry,
    outcome: &CatalogEditOutcome,
) {
    if let CatalogEditOutcome::Upserted(Some(Ok(Some(spec)))) = outcome
        && let Err(error) = router.refresh_cost_map(registry)
    {
        tracing::error!(
            id = spec.id().unwrap_or_default(),
            error = %error,
            "the router's cost map could not be rebuilt after the deployment upsert"
        );
    }
    router.store_live_cost(&registry.model_cost);
}
