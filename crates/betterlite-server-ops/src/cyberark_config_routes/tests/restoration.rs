#![cfg(test)]

use super::super::{PATH, router};
use super::fixtures::{Fixture, request};
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use rstest::rstest;
use std::sync::atomic::Ordering;

#[rstest]
#[case::absent_base(false)]
#[case::invalid_previous(true)]
#[tokio::test]
async fn persistence_failure_falls_back_to_vault(#[case] invalid_previous: bool) {
    let fixture = Fixture::new();
    seed_previous_vault_state(&fixture, invalid_previous);
    fixture.store.fail.store(true, Ordering::SeqCst);
    let (status, reply) = request(&router(fixture.state.clone()), "POST", PATH, r#"{"cyberark_api_base":"https://new","cyberark_api_key":"new-secret","refresh_interval":"300"}"#).await;
    assert_eq!(status, 500);
    assert!(!reply.to_string().contains("sensitive"));
    let runtime = fixture.state.runtime.lock().unwrap();
    assert_eq!(
        runtime.control.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    assert!(runtime.marker.vault_last_config.is_none());
    assert!(runtime.marker.cyberark_last_config.is_none());
    assert!(runtime.control.cyberark_client().is_none());
    drop(runtime);
    assert!(fixture.audit.0.lock().unwrap().is_empty());
}

fn seed_previous_vault_state(fixture: &Fixture, invalid_previous: bool) {
    let mut runtime = fixture.state.runtime.lock().unwrap();
    if invalid_previous {
        runtime
            .environment
            .boot
            .insert("CYBERARK_REFRESH_INTERVAL".to_owned(), "invalid".to_owned());
    } else {
        runtime.environment.boot.clear();
    }
    runtime
        .environment
        .boot
        .insert("HCP_VAULT_ADDR".to_owned(), "https://vault".to_owned());
    runtime.marker.vault_last_config = Some(JsonValue::Bool(true));
    drop(runtime);
}

#[tokio::test]
async fn delete_without_snapshot_clears_cyberark() {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "POST", PATH, "{}").await.0, 200);
    fixture
        .state
        .runtime
        .lock()
        .unwrap()
        .marker
        .cyberark_boot_env = None;
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    assert!(fixture.values().is_empty());
    assert!(
        fixture
            .state
            .runtime
            .lock()
            .unwrap()
            .control
            .active_manager()
            .is_none()
    );
}

#[tokio::test]
async fn missing_row_without_snapshot_keeps_other_manager() {
    let fixture = Fixture::new();
    let (status, reply) = request(&router(fixture.state.clone()), "DELETE", PATH, "").await;
    assert_eq!(status, 200);
    assert_eq!(
        reply["message"],
        "CyberArk configuration deleted successfully"
    );
    assert!(fixture.values().is_empty());
    assert!(fixture.initializations.lock().unwrap().is_empty());
    assert!(fixture.audit.0.lock().unwrap().is_empty());
}
