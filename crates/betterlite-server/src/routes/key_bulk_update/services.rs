use super::run::UNAVAILABLE;
use crate::state::{ServerState, central_auth_checks::CentralPorts, shared::routed_stores};
use betterlite_auth::{
    auth_org_lookup::organization::OrgLookup, auth_user_lookup::lookup::UserLookup,
};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server_management::{
    key_bulk_update::error::BulkError, key_limit_policy::reads::PostgresKeyLimitReads,
};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::task::TaskTracker;

pub(super) struct Services {
    pub(super) stores: RoutedStores,
    pub(super) central: Arc<CentralPorts>,
    pub(super) users: Arc<UserLookup>,
    pub(super) reads: PostgresKeyLimitReads,
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn resolve(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
) -> Result<Services, BulkError> {
    let stores = routed_stores(state).ok_or(UNAVAILABLE)?;
    let central = state
        .virtual_key_auth
        .central_ports
        .install(state, || Some(stores.clone()), tasks)
        .ok_or(UNAVAILABLE)?;
    let users = state
        .auth_key_validation
        .user_lookup(state, Some(tasks))
        .ok_or(UNAVAILABLE)?;
    assemble(stores, central, users)
}

#[cfg_attr(test, mutants::skip)]
fn assemble(
    stores: RoutedStores,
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
        store: stores.writer.as_ref().clone(),
        projects,
        users: user_store,
        now: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_source| UNAVAILABLE)?
            .as_secs_f64(),
    };
    Ok(Services {
        stores,
        central,
        users,
        reads,
    })
}
