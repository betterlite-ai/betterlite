#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::user_delete::error::UserDeleteError;
use betterlite_server_management::user_delete::request::DeleteUserRequest;
use tokio_util::task::TaskTracker;

use crate::routes::tests::{empty_config, state_for};
use crate::routes::user_delete::{Wiring, call_service};
use crate::state::audit_sink::Slot as AuditSinkSlot;

use super::{audit_stack, local_invalidation};

#[tokio::test]
async fn the_route_installs_local_invalidation() {
    let state = state_for(&empty_config());
    assert!(local_invalidation(&state).is_some());
}

#[tokio::test]
async fn call_service_reports_the_session_error() {
    let state = state_for(&empty_config());
    let store = Arc::new(PostgresStore { pool: None });
    let jwt = DatabaseJwtMappings {
        stores: RoutedStores::writer_only(Arc::clone(&store)),
        default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        tracker: Arc::new(DbLookupStallTracker {
            clock: DatabaseClock,
            last_hit: Mutex::new(None),
        }),
        tasks: TaskTracker::new(),
    };
    let invalidation = local_invalidation(&state).expect("the route installs a local invalidation");
    let parts = AuditSinkSlot::parts(&state);
    let (audit, key_audit) = audit_stack(&state);
    assert!(Arc::ptr_eq(&audit.sink, &parts.sink));
    assert!(Arc::ptr_eq(&audit.spawner, &parts.spawner));
    assert!(Arc::ptr_eq(&key_audit.scheduler, &parts.scheduler));
    let wiring = Wiring {
        store: store.as_ref(),
        jwt: &jwt,
        invalidation: &invalidation,
        audit: audit.as_ref(),
        key_audit: key_audit.as_ref(),
    };
    let auth = constructed_identity(None, Some(UserRole::ProxyAdmin), None).expect("the caller");
    let request = DeleteUserRequest {
        user_ids: vec![String::from("u1")],
    };
    let error = Box::pin(call_service(wiring, &request, (&auth, None), None))
        .await
        .expect_err("the pool-less store cannot answer the delete");
    assert!(
        matches!(&error, UserDeleteError::Database(_)),
        "the unconnected store reaches the caller as a database error: {error:?}"
    );
}
