use std::sync::Arc;

use axum::Router;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::store::BudgetStore;
use jiff::tz::TimeZoneDatabase;

use crate::state::ServerState;
use crate::state::shared::routed_stores;

use self::state::BudgetApiState;

mod http;
mod state;
mod tests;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store = routed_stores(state)
        .map(|stores| -> Arc<dyn BudgetStore> { Arc::new(PostgresBudgetStore { stores }) });
    http::mount(Arc::new(BudgetApiState {
        store,
        reset: state.config.sections.budget_reset.clone(),
        database: TimeZoneDatabase::from_env(),
    }))
}
