use std::sync::{Arc, Mutex};

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::key_delete::caller::DeleteCaller;
use betterlite_server_management::key_delete::error::KeyDeleteError;
use betterlite_server_management::key_delete::postgres::{
    AuthStoreInvalidation, PostgresKeyDelete, PostgresKeyGroups,
};
use betterlite_server_management::key_delete::response::DeleteResponse;
use tokio_util::task::TaskTracker;

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::app::spend::cli_writer_store;
use crate::key_archive::clock::SystemArchiveClock;
use crate::proxy_request_contracts::key::KeyRequest;
use crate::routes::key_update::events::{KeyEventDispatch, configured};
use crate::state::ServerState;
use crate::state::auth_key_lookup::{SharedCacheEviction, Slot};

pub(crate) struct KeyDeleteState {
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) jwt: Option<DatabaseJwtMappings>,
    pub(crate) cache: SharedCacheEviction,
    pub(crate) invalidation: Option<Arc<AuthInvalidation>>,
    pub(crate) availability: Availability,
    pub(crate) notices: Arc<BugReportNotices>,
    pub(in crate::routes) events: Arc<KeyEventDispatch>,
}

pub(super) struct DeletedHookValues {
    pub(super) request: KeyRequest,
    pub(super) rows: Vec<LiteLLMVerificationToken>,
    pub(super) response: DeleteResponse,
    pub(super) caller: DeleteCaller,
    pub(super) changed_by: Option<String>,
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
        events: Arc::new(configured(state)),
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

// The tables, auth cache and key groups delete_verification_tokens writes through, for the route and the UI session cleanup alike.
pub(super) struct DeletePorts<'state> {
    pub(super) tables: PostgresKeyDelete<'state>,
    pub(super) jwt: &'state DatabaseJwtMappings,
    pub(super) invalidation: AuthStoreInvalidation<'state>,
    pub(super) groups: PostgresKeyGroups<'state>,
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn delete_ports(state: &KeyDeleteState) -> Result<DeletePorts<'_>, KeyDeleteError> {
    let (Some(store), Some(jwt), Some(shared)) = (
        state.database.as_deref(),
        state.jwt.as_ref(),
        state.invalidation.as_deref(),
    ) else {
        return Err(KeyDeleteError::NoDatabase);
    };
    Ok(DeletePorts {
        tables: PostgresKeyDelete {
            store,
            clock: &SystemArchiveClock,
        },
        jwt,
        invalidation: AuthStoreInvalidation {
            invalidation: shared,
        },
        groups: PostgresKeyGroups {
            store,
            availability: &state.availability,
            cache: shared,
        },
    })
}
