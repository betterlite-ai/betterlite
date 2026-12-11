use std::sync::{Arc, Mutex};

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::app::spend::cli_writer_store;
use crate::state::ServerState;
use crate::state::auth_key_lookup::{SharedCacheEviction, Slot};

pub(crate) struct KeyDeleteState {
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) jwt: Option<DatabaseJwtMappings>,
    pub(crate) cache: SharedCacheEviction,
    pub(crate) invalidation: Option<Arc<AuthInvalidation>>,
    pub(crate) availability: Availability,
    pub(crate) notices: Arc<BugReportNotices>,
}

#[cfg_attr(test, mutants::skip)]
pub(in crate::routes) fn build(state: &Arc<ServerState>) -> Arc<KeyDeleteState> {
    let invalidation =
        Slot::composed(&state.auth_key_lookup).map(|composed| Arc::clone(&composed.invalidation));
    let database = cli_writer_store(state);
    let jwt = database.as_ref().map(|store| mappings(state, store));
    Arc::new(KeyDeleteState {
        database,
        jwt,
        cache: SharedCacheEviction {
            invalidation: invalidation.clone(),
        },
        invalidation,
        availability: Availability::default(),
        notices: Arc::clone(&state.proxy_diagnostics.notices),
    })
}

#[cfg_attr(test, mutants::skip)]
fn mappings(state: &Arc<ServerState>, store: &Arc<PostgresStore>) -> DatabaseJwtMappings {
    DatabaseJwtMappings {
        reader: store.as_ref().clone(),
        default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        tracker: Arc::new(DbLookupStallTracker {
            clock: DatabaseClock,
            last_hit: Mutex::new(None),
        }),
        tasks: TaskTracker::new(),
    }
}
