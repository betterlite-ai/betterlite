mod error;
mod http;
mod state;

mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_server_management::customer_create::cache::NoopEndUserCache;
use betterlite_server_management::customer_update::store::{
    CustomerUpdateStore, PostgresCustomerUpdateStore,
};

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

use self::state::CustomerUpdateRouteState;

// the update and delete aliases over the booted server's database and the diagnostic notices
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store: Option<Arc<dyn CustomerUpdateStore>> =
        cli_writer_store(state).map(|store| -> Arc<dyn CustomerUpdateStore> {
            Arc::new(PostgresCustomerUpdateStore::new(store))
        });
    http::mount(Arc::new(CustomerUpdateRouteState {
        store,
        cache: Arc::new(NoopEndUserCache),
        diagnostics: Arc::clone(&state.proxy_diagnostics.notices),
    }))
}
