use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::resolution::{ResolutionContext, ResolutionError};
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::metadata::{ModelMetadataSource, RouterMetadata};
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::GroupSources;
use futures_util::FutureExt as _;

use super::model_info::InstalledRouter;
use super::router::ProxyRouter;

// Router.cached_model_group_info over B10047: the group's cached aggregation over every row the name lists.
pub fn model_group_info(
    router: &ProxyRouter,
    model_group: &str,
) -> Result<Option<ModelGroupInfo>, GroupInfoError<ResolutionError>> {
    let loaded = router.lookup.model_cost.load();
    let installed = InstalledRouter::new(router, &loaded);
    let catalog = CatalogSnapshot {
        catalog: &installed.snapshot,
    };
    let queries = router.catalog_queries(&installed.snapshot);
    cached_group_info(
        &queries,
        &installed.metadata(&catalog),
        &installed.resolution,
        router,
        model_group,
    )
}

// The group aggregation over one metadata read, with the openai parameter source the group info asks.
fn cached_group_info<Source>(
    queries: &CatalogQueries<'_>,
    metadata: &RouterMetadata<'_, '_, '_, Source>,
    resolution: &ResolutionContext<'_>,
    router: &ProxyRouter,
    model_group: &str,
) -> Result<Option<ModelGroupInfo>, GroupInfoError<ResolutionError>>
where
    Source: ModelMetadataSource,
{
    let providers = ContextProviderResolver { resolution };
    let cost_map = router.cost_map_snapshot();
    let fast_mode = router.fast_mode_snapshot();
    let parameters = ChatParams {
        resolution,
        cost_map: &cost_map,
    };
    let sources = GroupSources {
        deployment_info: metadata,
        providers: &providers,
        parameters: &parameters,
        cost_map: &cost_map,
        fast_mode_catalog: &fast_mode,
    };
    let mut keys = ModelCostKeys::default();
    let answer = queries
        .cached_model_group_info(&sources, model_group, &mut keys)
        .now_or_never();
    answer.unwrap_or_else(|| {
        tracing::debug!("the model group info read did not finish synchronously");
        Ok(None)
    })
}
