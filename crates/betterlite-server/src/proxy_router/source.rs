use std::sync::PoisonError;

use betterlite_core::shadow_requests::surfaces::environment::NoParameters;
use betterlite_models::full_model_metadata::HelperSources;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionContext, ResolutionError};
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::deployment_model_info::deployment_info::get_deployment_model_info;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::metadata::{
    HelperModelMetadata, ModelMetadataSource, RouterMetadata,
};
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::GroupSources;
use futures_util::FutureExt as _;

use crate::cost_service::name_normalizers;

use super::router::ProxyRouter;

impl ProxyRouter {
    // Router.cached_deployment_model_info over B844: the id's own entry merged over litellm.get_model_info of the backend model.
    #[must_use]
    pub(crate) fn deployment_model_info(
        &self,
        model_id: &str,
        model_name: &str,
    ) -> Option<JsonObject> {
        let snapshot = self.catalog_snapshot();
        let resolution = self.lookup.resolution();
        let environment = model_metadata_environment(&self.cost_map, &resolution);
        let helper = HelperSources {
            environment: &environment,
            dynamic: &NoDynamicMetadata,
            hf: &self.hf,
        };
        let source = HelperModelMetadata {
            sources: &helper,
            cache: &self.model_info_cache,
        };
        let registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        let catalog = CatalogSnapshot { catalog: &snapshot };
        let metadata = RouterMetadata {
            snapshot: &catalog,
            discovery: &self.discovery,
            registry: &registry,
            resolution: &resolution,
            source: &source,
        };
        let mut keys = ModelCostKeys::default();
        get_deployment_model_info(&metadata, model_id, model_name, &mut keys)
            .now_or_never()
            .flatten()
    }

    // Router.cached_model_group_info over B10047: the group's cached aggregation over every row the name lists.
    pub(crate) fn model_group_info(
        &self,
        model_group: &str,
    ) -> Result<Option<ModelGroupInfo>, GroupInfoError<ResolutionError>> {
        let snapshot = self.catalog_snapshot();
        let resolution = self.lookup.resolution();
        let environment = model_metadata_environment(&self.cost_map, &resolution);
        let helper = HelperSources {
            environment: &environment,
            dynamic: &NoDynamicMetadata,
            hf: &self.hf,
        };
        let source = HelperModelMetadata {
            sources: &helper,
            cache: &self.model_info_cache,
        };
        let registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        let catalog = CatalogSnapshot { catalog: &snapshot };
        let metadata = RouterMetadata {
            snapshot: &catalog,
            discovery: &self.discovery,
            registry: &registry,
            resolution: &resolution,
            source: &source,
        };
        let queries = self.catalog_queries(&snapshot);
        cached_group_info(&queries, &metadata, &resolution, self, model_group)
    }
}

// The group aggregation over one metadata read, with the parameter source no request has asked for yet.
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
    let parameters = NoParameters;
    let sources = GroupSources {
        deployment_info: metadata,
        providers: &providers,
        parameters: &parameters,
        cost_map: &router.cost_map,
        fast_mode_catalog: &router.fast_mode,
    };
    let mut keys = ModelCostKeys::default();
    let answer = queries
        .cached_model_group_info(&sources, model_group, &mut keys)
        .now_or_never();
    match answer {
        Some(result) => result,
        None => {
            tracing::debug!("the model group info read did not finish synchronously");
            Ok(None)
        }
    }
}

// The B205 tables litellm.get_model_info reads: the cost map, the catalog's generalizations and the resolver.
fn model_metadata_environment<'environment>(
    cost_map: &'environment ModelCostMap,
    resolution: &'environment ResolutionContext<'environment>,
) -> MetadataEnvironment<'environment> {
    MetadataEnvironment {
        model_cost: &cost_map.entries,
        vertex: &cost_map.vertex,
        generalizations: &resolution.catalog.generalizations,
        resolution,
        normalizers: name_normalizers(),
    }
}
