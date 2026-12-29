use std::sync::Arc;

use axum::Router;
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_server_management::tag_writes::ports::{DeploymentLookup, TagDeployment, TagStore};
use betterlite_server_management::tag_writes::postgres::PostgresTagStore;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::store::BudgetStore;
use jiff::tz::TimeZoneDatabase;

use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

use self::budget::TagBudgetTable;
use self::state::{NoopTagCache, TagWriteState};

mod budget;
mod http;
mod state;
mod tests;

// get_deployments_by_model over the configured model_list: the id index first, then every name match.
struct ConfiguredDeployments {
    deployments: Option<DeploymentSet>,
    server: Option<Arc<ServerState>>,
}

impl DeploymentLookup for ConfiguredDeployments {
    fn deployments_by_model(&self, model: &str) -> Vec<TagDeployment> {
        let Some(deployments) = &self.deployments else {
            return Vec::new();
        };
        let server = self.server.as_deref();
        // get_llm_provider's inference, from the same lookup the route's cost service prices with.
        let inferred = |name: &str| -> Option<String> {
            let service = server?.cost_service.service.as_ref().ok()?;
            let cost_snapshot = service.lookup.model_cost.load();
            let resolution = service.lookup.resolution(&cost_snapshot);
            inferred_provider(name, &resolution).map(|identity| identity.slug().to_owned())
        };
        let lookup = CatalogLookup {
            catalog: &deployments.catalog,
            model_group_alias: &deployments.aliases,
            routing_groups: &deployments.groups,
            inferred_provider: &inferred,
        };
        let Ok(by_id) = lookup.get_deployment(model) else {
            tracing::warn!("tag writes: the deployment id index could not be read");
            return Vec::new();
        };
        if let Some(row) = by_id {
            return row.id().map_or_else(Vec::new, |id| {
                vec![TagDeployment {
                    model_id: id.to_owned(),
                }]
            });
        }
        let Ok(rows) = lookup.get_model_list(Some(model), None) else {
            tracing::warn!("tag writes: the deployment name index could not be read");
            return Vec::new();
        };
        rows.iter()
            .filter_map(|row| {
                row.id().map(|id| TagDeployment {
                    model_id: id.to_owned(),
                })
            })
            .collect()
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let stores = routed_stores(state);
    let tag_store: Option<Arc<dyn TagStore>> = stores.as_ref().map(|routed| -> Arc<dyn TagStore> {
        Arc::new(PostgresTagStore {
            stores: routed.clone(),
        })
    });
    let budgets: Option<Arc<dyn BudgetStore>> =
        stores.as_ref().map(|routed| -> Arc<dyn BudgetStore> {
            Arc::new(PostgresBudgetStore {
                stores: routed.clone(),
            })
        });
    let budget_table = Arc::new(TagBudgetTable { stores });
    let deployments = DeploymentSet::from_config(&state.config)
        .inspect_err(
            |error| tracing::warn!(%error, "tag writes: the model_list could not be indexed"),
        )
        .ok();
    http::mount(Arc::new(TagWriteState {
        store: tag_store,
        cache: Arc::new(NoopTagCache),
        deployments: Arc::new(ConfiguredDeployments {
            deployments,
            server: Some(Arc::clone(state)),
        }),
        budgets,
        budget_table,
        reset: state.config.sections.budget_reset.clone(),
        database: TimeZoneDatabase::from_env(),
        router_configured: !state.executor.deployments.is_empty(),
    }))
}
