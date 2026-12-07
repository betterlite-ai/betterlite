use std::sync::Arc;

use axum::Router;
use betterlite_server_spend::budget_api::postgres::shared_store;
use jiff::tz::TimeZoneDatabase;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

use self::state::BudgetApiState;

mod http;
mod state;
mod tests;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store = cli_writer_store(state).map(shared_store);
    http::mount(Arc::new(BudgetApiState {
        store,
        reset: state.config.sections.budget_reset.clone(),
        database: TimeZoneDatabase::from_env(),
    }))
}
