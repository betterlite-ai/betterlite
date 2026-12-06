mod error;
mod http;
mod state;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_server_management::customer_create::cache::NoopEndUserCache;
use betterlite_server_management::customer_create::store::{CustomerStore, PostgresCustomerStore};
use jiff::tz::TimeZoneDatabase;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

use self::state::CustomerRouteState;

// the write routes over the booted server's database, router names and budget reset settings
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store = cli_writer_store(state)
        .map(|store| Arc::new(PostgresCustomerStore::new(store)) as Arc<dyn CustomerStore>);
    let model_names = state
        .executor
        .deployments
        .iter()
        .map(|deployment| deployment.model_group.clone())
        .collect::<Vec<_>>();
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
