use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use betterlite_auth::auth_limit_inputs::deployment::DeploymentLimitCatalog;
use betterlite_auth::rejection_provider::{DeploymentSnapshot, ProviderResolution, SnapshotError};
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionError, ResolutionRequest, ResolvedModel, resolve};
use betterlite_rate_limit::limiter_assembly::router_model_groups::RouterModelGroupResolver;
use betterlite_rate_limit::limiter_records::ModelGroupResolver;
use betterlite_rate_limit::request_scopes::deployment_health::{
    DeploymentHealthError, DeploymentHealthSource, DeploymentRef,
};
use betterlite_router::model_catalog_lookup::alias::{AliasMap, AliasTarget};
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use indexmap::IndexMap;

use crate::proxy_logging::adapters::limiter::legacy::catalog::HandleDeploymentLimitCatalog;
use crate::proxy_router::handle::RouterHandle;

pub(super) struct HandleDeploymentHealth {
    pub(super) router: Arc<RouterHandle>,
    pub(super) counters: Arc<RouterCounters<RoutingStateStore>>,
}

#[async_trait]
impl DeploymentHealthSource for HandleDeploymentHealth {
    async fn deployments_for_model(
        &self,
        model: &str,
    ) -> Result<Option<Vec<DeploymentRef>>, DeploymentHealthError> {
        let Some(router) = self.router.get() else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        let queries = router.catalog_queries(&snapshot);
        let specs = queries
            .lookup
            .get_model_list(Some(model), None)
            .map_err(|error| DeploymentHealthError {
                message: error.to_string(),
            })?;
        let deployments = specs
            .into_iter()
            .map(|spec| DeploymentRef {
                id: spec.id().map(str::to_owned),
            })
            .collect();
        Ok(Some(deployments))
    }

    async fn failures_this_minute(
        &self,
        deployment_id: &str,
    ) -> Result<i64, DeploymentHealthError> {
        if self.router.get().is_none() {
            return Ok(0_i64);
        }
        Ok(self.counters.failures_for_minute(deployment_id))
    }
}

pub(crate) struct HandleProviderResolution {
    pub(crate) router: Arc<RouterHandle>,
}

impl ProviderResolution for HandleProviderResolution {
    fn resolve(&self, model: &str) -> Result<ResolvedModel, ResolutionError> {
        let Some(router) = self.router.get() else {
            return Err(ResolutionError::MissingProvider {
                model: model.to_owned(),
            });
        };
        let router_resolution = router.lookup.resolution();
        let request = ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        resolve(&request, &router_resolution)
    }
}

pub(crate) struct HandleDeploymentSnapshot {
    pub(crate) router: Arc<RouterHandle>,
}

impl DeploymentSnapshot for HandleDeploymentSnapshot {
    fn model_list(&self) -> Result<Option<Arc<[Json]>>, SnapshotError> {
        let Some(router) = self.router.get() else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        let mut rows = Vec::with_capacity(snapshot.models.len());
        for spec in &snapshot.models {
            let mut params = JsonObject::new();
            if let Some(model) = spec.litellm_params.get("model") {
                params.insert("model".to_owned(), model.clone());
            }
            let mut row = JsonObject::new();
            row.insert("model_name".to_owned(), Json::Text(spec.model_name.clone()));
            row.insert("litellm_params".to_owned(), Json::Object(params));
            rows.push(Json::Object(row));
        }
        Ok(Some(Arc::from(rows)))
    }
}

// Aliases and deployment defaults must follow the same live router handle.
pub(crate) type HandleModelGroups = HandleDeploymentLimitCatalog;

impl ModelGroupResolver for HandleDeploymentLimitCatalog {
    fn resolve(&self, model: &str) -> Option<String> {
        let router = self.router.get()?;
        let resolver = RouterModelGroupResolver {
            aliases: Arc::new(RwLock::new(alias_table(&router.aliases))),
        };
        resolver.resolve(model)
    }

    fn deployment_catalog(&self) -> Option<&dyn DeploymentLimitCatalog> {
        Some(self)
    }
}

fn alias_table(aliases: &AliasMap) -> IndexMap<String, GroupAlias> {
    let mut table = IndexMap::new();
    for (alias, target) in aliases {
        let Some(model) = target.resolved() else {
            continue;
        };
        let hidden = match target {
            AliasTarget::Item {
                hidden: Some(Json::Bool(flag)),
                ..
            } => *flag,
            AliasTarget::Name(_) | AliasTarget::Unsupported(_) | AliasTarget::Item { .. } => {
                bool::default()
            }
        };
        table.insert(
            alias.clone(),
            GroupAlias {
                model: model.to_owned(),
                hidden,
            },
        );
    }
    table
}
