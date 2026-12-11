use super::run::UNAVAILABLE;
use crate::{
    app::spend::cli_writer_store,
    state::{ServerState, central_auth_checks::CentralPorts},
};
use betterlite_auth::{
    auth_org_lookup::organization::OrgLookup, auth_user_lookup::lookup::UserLookup,
};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::{
    key_bulk_update::error::BulkError, key_limit_policy::reads::PostgresKeyLimitReads,
};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::task::TaskTracker;

pub(super) struct Services {
    pub(super) store: Arc<PostgresStore>,
    pub(super) central: Arc<CentralPorts>,
    pub(super) users: Arc<UserLookup>,
    pub(super) reads: PostgresKeyLimitReads,
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn resolve(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
) -> Result<Services, BulkError> {
    let unavailable = UNAVAILABLE;
    let store = cli_writer_store(state).ok_or(unavailable)?;
    let central = state
        .virtual_key_auth
        .central_ports
        .install(state, || Some(Arc::clone(&store)), tasks)
        .ok_or(UNAVAILABLE)?;
    let users = state
        .auth_key_validation
        .user_lookup(state, Some(tasks))
        .ok_or(UNAVAILABLE)?;
    assemble(store, central, users)
}

#[cfg_attr(test, mutants::skip)]
fn assemble(
    store: Arc<PostgresStore>,
    central: Arc<CentralPorts>,
    users: Arc<UserLookup>,
) -> Result<Services, BulkError> {
    let user_store = users.store.clone().ok_or(UNAVAILABLE)?;
    let org = &central.org;
    let projects = OrgLookup {
        store: org.store.clone(),
        cache: Arc::clone(&org.cache),
        in_memory_ttl: org.in_memory_ttl,
    };
    let reads = PostgresKeyLimitReads {
        store: store.as_ref().clone(),
        projects,
        users: user_store,
        now: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_source| UNAVAILABLE)?
            .as_secs_f64(),
    };
    Ok(Services {
        store,
        central,
        users,
        reads,
    })
}
