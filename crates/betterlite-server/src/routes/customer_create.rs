mod error;
mod http;
mod state;

mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_config::types::Config;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_server_management::customer_create::cache::NoopEndUserCache;
use betterlite_server_management::customer_create::store::{CustomerStore, PostgresCustomerStore};
use jiff::tz::TimeZoneDatabase;

use crate::app::spend::cli_writer_store;
use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::state::ServerState;

use self::state::CustomerRouteState;

// Router.get_model_names(None): every model_list group, model_group_alias and callable routing group.
fn router_model_names(config: &Config) -> Vec<String> {
    let indexed = DeploymentSet::from_config(config)
        .inspect_err(|error| {
            tracing::warn!(
                %error,
                "customer create: the configured deployments could not be indexed"
            );
        })
        .ok();
    let Some(deployments) = indexed else {
        return Vec::new();
    };
    let inferred = |_model: &str| -> Option<String> { None };
    let lookup = CatalogLookup {
        catalog: &deployments.catalog,
        model_group_alias: &deployments.aliases,
        routing_groups: &deployments.groups,
        inferred_provider: &inferred,
    };
    lookup.get_model_names(None).unwrap_or_default()
}

// the write routes over the booted server's database, router names and budget reset settings
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store: Option<Arc<dyn CustomerStore>> = cli_writer_store(state)
        .map(|store| -> Arc<dyn CustomerStore> { Arc::new(PostgresCustomerStore::new(store)) });
    let model_names = router_model_names(&state.config);
    http::mount(Arc::new(CustomerRouteState {
        store,
        cache: Arc::new(NoopEndUserCache),
        router_configured: !state.executor.deployments.is_empty(),
        model_names,
        budget_reset: state.config.sections.budget_reset.clone(),
        timezone: TimeZoneDatabase::from_env(),
        diagnostics: Arc::clone(&state.proxy_diagnostics.notices),
    }))
}
