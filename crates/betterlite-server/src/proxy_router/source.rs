use std::sync::{Arc, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{JsonObject, ModelRegistry};
use betterlite_models::resolution::{ResolutionContext, ResolutionError};
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::deployment_model_info::deployment_info::get_deployment_model_info;
use betterlite_router::deployment_model_info::discovery::{
    CatalogSnapshot, get_discovered_model_info,
};
use betterlite_router::deployment_model_info::metadata::{ModelMetadataSource, RouterMetadata};
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::GroupSources;
use betterlite_router_ports::proxy_router::model_info::{
    RouterModelInfoLookup as _, RouterModelMetadata,
};
use betterlite_router_ports::proxy_router::parameters::OpenAiParameters;
use futures_util::FutureExt as _;

use crate::model_info_search::enrich::{ModelInfoCatalog, RouterSource};

use super::router::ProxyRouter;

// The tables one installed-router read borrows: its catalog snapshot, resolver, port and registration registry.
struct InstalledRouter<'router> {
    snapshot: Arc<DeploymentCatalog>,
    resolution: ResolutionContext<'router>,
    discovery: &'router DiscoveryCache,
    source: RouterModelMetadata<'router>,
    registry: MutexGuard<'router, ModelRegistry>,
}

impl<'router> InstalledRouter<'router> {
    fn new(router: &'router ProxyRouter) -> Self {
        let registry = router
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Self {
            snapshot: router.catalog_snapshot(),
            resolution: router.lookup.resolution(),
            discovery: &router.discovery,
            source: RouterModelMetadata { router },
            registry,
        }
    }

    // the metadata the deployment read and the group aggregation both borrow
    fn metadata<'read, 'catalog>(
        &'read self,
        catalog: &'read CatalogSnapshot<'catalog>,
    ) -> RouterMetadata<'read, 'catalog, 'router, RouterModelMetadata<'router>> {
        RouterMetadata {
            snapshot: catalog,
            discovery: self.discovery,
            registry: &self.registry,
            resolution: &self.resolution,
            source: &self.source,
        }
    }
}

// Router.cached_deployment_model_info over B844: the id's own entry merged over litellm.get_model_info of the backend model.
pub(crate) fn deployment_model_info(
    router: &Arc<ProxyRouter>,
    model_id: &str,
    model_name: &str,
) -> Option<JsonObject> {
    let ports = ProxyRouterModelInfo {
        router: Arc::clone(router),
    };
    let installed = InstalledRouter::new(&ports.router);
    let catalog = CatalogSnapshot {
        catalog: &installed.snapshot,
    };
    let mut keys = ModelCostKeys::default();
    get_deployment_model_info(
        &installed.metadata(&catalog),
        model_id,
        model_name,
        &mut keys,
    )
    .now_or_never()
    .flatten()
}

// Router.cached_model_group_info over B10047: the group's cached aggregation over every row the name lists.
pub(crate) fn model_group_info(
    router: &Arc<ProxyRouter>,
    model_group: &str,
) -> Result<Option<ModelGroupInfo>, GroupInfoError<ResolutionError>> {
    let ports = ProxyRouterModelInfo {
        router: Arc::clone(router),
    };
    let installed = InstalledRouter::new(&ports.router);
    let catalog = CatalogSnapshot {
        catalog: &installed.snapshot,
    };
    let queries = ports.router.catalog_queries(&installed.snapshot);
    cached_group_info(
        &queries,
        &installed.metadata(&catalog),
        &installed.resolution,
        &ports.router,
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
    let parameters = OpenAiParameters {
        resolution,
        cost_map: &router.cost_map,
    };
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
    answer.unwrap_or_else(|| {
        tracing::debug!("the model group info read did not finish synchronously");
        Ok(None)
    })
}

// B849's enrich_context ports over the installed router: litellm.get_model_info and get_discovered_model_info.
pub(crate) struct ProxyRouterModelInfo {
    pub(crate) router: Arc<ProxyRouter>,
}

#[async_trait]
impl ModelInfoCatalog for ProxyRouterModelInfo {
    async fn model_info(&self, model: &str, provider: Option<&str>) -> Option<JsonObject> {
        self.router.model_info(model, provider)
    }
}

impl RouterSource for ProxyRouterModelInfo {
    // LiteLLM writes str() of a cached Python client here, an object repr docs/compatibility.md leaves out
    fn async_client_name(&self, _model_id: Option<&str>) -> Option<String> {
        None
    }

    fn discovered_model_info(&self, model_id: Option<&str>) -> JsonObject {
        let snapshot = self.router.catalog_snapshot();
        get_discovered_model_info(
            &CatalogSnapshot { catalog: &snapshot },
            &self.router.discovery,
            model_id,
        )
    }
}
