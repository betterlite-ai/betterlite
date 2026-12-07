use std::sync::Arc;

use axum::Router;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::store::BudgetStore;
use jiff::tz::TimeZoneDatabase;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

mod http;
mod state;
mod tests;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store: Option<Arc<dyn BudgetStore>> = cli_writer_store(state)
        .map(|store| Arc::new(PostgresBudgetStore::new(store)) as Arc<dyn BudgetStore>);
    http::mount(Arc::new(BudgetApiState {
        store,
        reset: state.config.sections.budget_reset.clone(),
        database: TimeZoneDatabase::from_env(),
    }))
}
