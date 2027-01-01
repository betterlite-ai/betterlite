#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_server_management::credential_store::CredentialStore as _;

use super::stores::PostgresCredentials;
use crate::routes::tests::{ReplicaPair, state_for};
use crate::state::auth_key_lookup::tests::shared_config;

#[test]
fn model_patch_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let route = super::route_state(&state);
    let audit = route
        .audit
        .as_ref()
        .expect("a writer store makes the route audit");
    let parts = &state.audit_sink.parts;
    assert!(Arc::ptr_eq(audit, &parts.sink));
    assert!(Arc::ptr_eq(&route.audit_spawner, &parts.spawner));
}

#[tokio::test]
async fn credential_validation_pins_only_a_healthy_writer() {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_CredentialsTable"
               (credential_id, credential_name, credential_values, created_by, updated_by)
           VALUES ('id', 'SIDE', '{}', 'test', 'test')"#,
    )
    .await;
    let credentials = PostgresCredentials {
        client: pair.stores.client(),
    };
    assert!(credentials.find_by_name("writer").await.unwrap().is_some());
    assert!(credentials.find_by_name("replica").await.unwrap().is_none());
    let availability = &pair.stores.availability;
    availability
        .writer_unavailable
        .store(true, Ordering::SeqCst);
    assert!(credentials.find_by_name("replica").await.unwrap().is_some());
    pair.degrade();
    assert!(credentials.find_by_name("writer").await.unwrap().is_some());
    pair.close().await;
}
