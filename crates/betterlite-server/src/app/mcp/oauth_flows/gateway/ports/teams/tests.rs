#![cfg(test)]

use super::{Admin, Read, TeamStoreError, backend, database_fault, observed};
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::jwt_provisioning::build::build;
use betterlite_db::{database_replica::stores::RoutedStores, postgres_store::errors::DbError};
use betterlite_server_management::jwt_auth::admin::AdminUsers as _;
use std::sync::Arc;

#[test]
fn team_record_errors_are_not_connectivity_failures() {
    let source = Read::Repository(DbError::CreateNull);
    let read = TeamStoreError::Read(Box::new(source));
    assert_eq!(database_fault(&read), None);
}

#[tokio::test]
async fn team_scope_keeps_admin_and_access_group_lookups() {
    let db = AgentDatabase::start().await;
    db.run(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('admin','proxy_admin')"#)
        .await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&empty_config(), Some(stores));
    let built = build(&state).unwrap();
    let team = state.jwt_team_authorization.compose(&state, &built);
    let cause = Arc::default();
    let services = observed(&team.services, &cause);
    let admin = Admin(Arc::clone(&services));
    let loaded = admin
        .admin_user(Some("admin"), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.user_id, "admin");
    let missing = admin.admin_user(Some("absent"), None).await.unwrap();
    assert!(missing.is_none());
    db.store().pool.unwrap().close();
    admin.admin_user(Some("uncached"), None).await.unwrap_err();
    let source = &services.lookup.database.as_ref().unwrap().store;
    source
        .find_access_group("uncached", true)
        .await
        .unwrap_err();
    drop(admin);
    drop(services);
    drop(team);
    drop(built);
    drop(state);
    db.close().await;
}

#[tokio::test]
async fn exchange_uses_an_injected_backend_without_team_services() {
    let mut config = empty_config();
    config.sections.jwt_verification.issuer = Some("https://issuer.example".to_owned());
    let source = state_for(&config);
    source.jwt_auth.install(&source).await.unwrap();
    let ports = source.auth_backend_dispatch.ports();
    let original = ports.backend.clone().unwrap();
    let state = state_for(&empty_config());
    state.auth_backend_dispatch.install(ports).unwrap();
    let selected = backend(&state, &Arc::default()).unwrap();
    assert!(Arc::ptr_eq(&original, &selected));
}
