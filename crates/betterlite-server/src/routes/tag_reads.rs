use std::sync::Arc;

use axum::Router;
use betterlite_server_management::tag_reads::ports::{TagDailyActivity, TagReadStore};
use betterlite_server_management::tag_reads::postgres::PostgresTagReadStore;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

mod daily;
mod http;
mod tests;

// The store and the daily activity port as cli_writer_store resolved them; both stay None without a database.
pub(crate) struct TagReadState {
    pub(crate) store: Option<Arc<dyn TagReadStore>>,
    pub(crate) activity: Option<Arc<dyn TagDailyActivity>>,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let database = cli_writer_store(state);
    let store: Option<Arc<dyn TagReadStore>> =
        database.as_ref().map(|writer| -> Arc<dyn TagReadStore> {
            Arc::new(PostgresTagReadStore {
                store: Arc::clone(writer),
            })
        });
    let activity: Option<Arc<dyn TagDailyActivity>> =
        database
            .as_ref()
            .map(|writer| -> Arc<dyn TagDailyActivity> {
                Arc::new(daily::DatabaseTagDailyActivity {
                    store: Arc::clone(writer),
                })
            });
    http::mount(Arc::new(TagReadState { store, activity }))
}
