use std::sync::Arc;

use axum::Router;
use betterlite_server_management::tag_reads::ports::{TagDailyActivity, TagReadStore};
use betterlite_server_management::tag_reads::postgres::PostgresTagReadStore;

use crate::state::ServerState;
use crate::state::shared::routed_stores;

mod daily;
mod http;
mod tests;

// The store and the daily activity port over the routed stores; both stay None without a database.
pub(crate) struct TagReadState {
    pub(crate) store: Option<Arc<dyn TagReadStore>>,
    pub(crate) activity: Option<Arc<dyn TagDailyActivity>>,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let database = routed_stores(state);
    let store: Option<Arc<dyn TagReadStore>> =
        database.as_ref().map(|stores| -> Arc<dyn TagReadStore> {
            Arc::new(PostgresTagReadStore {
                store: Arc::clone(&stores.writer),
            })
        });
    let activity: Option<Arc<dyn TagDailyActivity>> =
        database.map(|stores| -> Arc<dyn TagDailyActivity> {
            Arc::new(daily::DatabaseTagDailyActivity { stores })
        });
    http::mount(Arc::new(TagReadState { store, activity }))
}
