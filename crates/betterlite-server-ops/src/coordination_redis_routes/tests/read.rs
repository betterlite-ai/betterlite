use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};

use super::support::{
    FakeDatabase, FakeSettings, Harness, HarnessParts, HarnessSwitch, ProbePlan, REDACTED, admin,
    get, json,
};
use crate::coordination_redis_routes::audit::AuditAdmission;
use crate::coordination_redis_routes::settings::SettingsFailure;

fn with_current(value: JsonValue) -> HarnessParts {
    let mut parts = HarnessParts::default();
    parts.settings.current = Ok(Some(value));
    parts
}

#[tokio::test]
async fn the_read_masks_credentials_and_keeps_other_values() {
    let harness = Harness::start(with_current(json!({
        "host": "redis-a",
        "port": 6379,
        "password": "secret",
        "sentinel_password": "sentinel-secret",
        "url": "redis://:secret@redis-a:6379/0",
        "username": "default",
        "ssl": true
    })));
    let (status, body) = get(&harness, admin()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["values"]["host"], "redis-a");
    assert_eq!(body["values"]["port"], 6379_u16);
    assert_eq!(body["values"]["username"], "default");
    assert_eq!(body["values"]["ssl"], true);
    assert_eq!(body["values"]["password"], REDACTED);
    assert_eq!(body["values"]["sentinel_password"], REDACTED);
    assert_eq!(body["values"]["url"], REDACTED);
    assert_eq!(body["source"], "coordination_redis");
    let text = serde_json::to_string(&body).unwrap();
    assert!(!text.contains("sentinel-secret"));
    assert!(!text.contains("redis://:secret@"));
}

#[tokio::test]
async fn the_field_catalog_carries_the_masked_value_for_every_setting() {
    let harness = Harness::start(with_current(json!({
        "host": "redis-a",
        "password": "secret"
    })));
    let (status, body) = get(&harness, admin()).await;
    assert_eq!(status, StatusCode::OK);
    let fields = body["fields"].as_array().unwrap();
    let password = fields
        .iter()
        .find(|field| field["field_name"] == "password")
        .unwrap();
    assert_eq!(password["field_value"], REDACTED);
    let host = fields
        .iter()
        .find(|field| field["field_name"] == "host")
        .unwrap();
    assert_eq!(host["field_value"], "redis-a");
}

#[tokio::test]
async fn the_source_falls_back_to_a_redis_cache_backend() {
    let parts = HarnessParts {
        settings: FakeSettings::default(),
        database: Some(FakeDatabase::default()),
        invalidation_fails: HarnessSwitch(false),
        probe: ProbePlan::Healthy,
        audit_enabled: HarnessSwitch(true),
        audit_admission: AuditAdmission::Accepted,
        store_model_in_db: HarnessSwitch(true),
        cache_is_redis: HarnessSwitch(true),
        environment: BTreeMap::new(),
        general_settings_yaml: BTreeMap::new(),
    };
    let harness = Harness::start(parts);
    let (status, body) = get(&harness, admin()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["source"], "cache_backend");
    assert_eq!(body["values"], json!({}));
}

#[tokio::test]
async fn the_source_falls_back_to_the_environment() {
    let parts = HarnessParts {
        settings: FakeSettings::default(),
        database: Some(FakeDatabase::default()),
        invalidation_fails: HarnessSwitch(false),
        probe: ProbePlan::Healthy,
        audit_enabled: HarnessSwitch(true),
        audit_admission: AuditAdmission::Accepted,
        store_model_in_db: HarnessSwitch(true),
        cache_is_redis: HarnessSwitch(false),
        environment: BTreeMap::from([("REDIS_HOST".to_owned(), "env-redis".to_owned())]),
        general_settings_yaml: BTreeMap::new(),
    };
    let harness = Harness::start(parts);
    let (status, body) = get(&harness, admin()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["source"], "environment");
}

#[tokio::test]
async fn the_read_checks_the_live_manager_for_a_redis_source() {
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() =
        BTreeMap::from([("REDIS_HOST".to_owned(), "redis.example".to_owned())]);
    let harness = Harness::start(HarnessParts::default());
    let secrets = &harness.probe.secrets;
    let installed = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["REDIS_HOST".to_owned()]),
        Arc::clone(&secrets.environment),
    );
    *secrets.lookup.manager.write().unwrap() = installed.lookup.manager.read().unwrap().clone();
    let (status, body) = get(&harness, admin()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["source"], "environment");
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["REDIS_HOST"]);
    assert_eq!(body["values"], json!({}));

    reader.answers.lock().unwrap().clear();
    let (missing_status, missing) = get(&harness, admin()).await;
    assert_eq!(missing_status, StatusCode::OK);
    assert_eq!(missing["source"], JsonValue::Null);

    secrets
        .environment
        .lock()
        .await
        .insert("REDIS_URL".to_owned(), "redis://cache:6379".to_owned());
    let (updated_status, updated) = get(&harness, admin()).await;
    assert_eq!(updated_status, StatusCode::OK);
    assert_eq!(updated["source"], "environment");
}

#[tokio::test]
async fn the_source_is_null_when_no_source_supplies_a_connection() {
    let harness = Harness::start(HarnessParts::default());
    let (status, body) = get(&harness, admin()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["source"], JsonValue::Null);
    assert_eq!(body["values"], json!({}));
    let fields = body["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 4);
    let host = fields
        .iter()
        .find(|field| field["field_name"] == "host")
        .unwrap();
    assert_eq!(host["field_value"], JsonValue::Null);
}

#[tokio::test]
async fn a_failed_settings_read_returns_500() {
    let mut parts = HarnessParts::default();
    parts.settings.current = Err(SettingsFailure::Database("the read failed".to_owned()));
    let harness = Harness::start(parts);
    let (status, body) = get(&harness, admin()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"],
        "Error reading coordination Redis settings: the read failed"
    );
}
