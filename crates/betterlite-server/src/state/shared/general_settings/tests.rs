#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_ops::config_fields::litellm_fields::UI_FIELDS;
use betterlite_server_ops::config_fields::ports::ConfigFieldRuntime as _;
use betterlite_server_ops::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldUpdate, GeneralSettingsStore as _,
};
use betterlite_server_ops::settings_services::keys::SettingKey;
use betterlite_server_ops::settings_services::ports::LitellmSettingPublisher as _;
use betterlite_server_spend::cost_settings_routes::port::{
    ConfigOverlayPort as _, LitellmSettingUpdate,
};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::SecretString;
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use crate::routes::tests::{empty_config, state_for, state_over};
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::shared_from_startup;

const UI_ACCESS_MODE: &str = "ui_access_mode";
const BLOCK_UNPRICED: &str = "block_requests_for_models_without_pricing";
const AUDIT_ROWS_SQL: &str = r#"SELECT "table_name" FROM "LiteLLM_AuditLog""#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Arc<PostgresStore>) {
    let url = Environment::parse_from(["general-settings-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .build()
        .unwrap();
    (fixture, Arc::new(PostgresStore { pool: Some(pool) }))
}

#[tokio::test]
async fn general_settings_store_locks_the_outputs_live_config() {
    let config = empty_config();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let outputs = StartupOutputs::in_memory().unwrap();
    let live = Arc::clone(&outputs.config_sync.live_config);
    let shared = shared_from_startup(&config, &chat, outputs, &TaskTracker::new(), false)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&shared.general_settings.state.config, &live));
}

#[test]
fn general_settings_audit_is_the_slot_sink() {
    let state = state_for(&empty_config());
    let parts = &state.audit_sink.parts;
    assert!(Arc::ptr_eq(
        &state.shared.general_settings.state.audit,
        &parts.sink
    ));
}

#[tokio::test]
async fn general_settings_update_changes_the_live_state() {
    let (fixture, store) = database().await;
    let state = state_over(
        &empty_config(),
        Some(RoutedStores::writer_only(Arc::clone(&store))),
    );
    state
        .shared
        .general_settings
        .update_field(ConfigFieldUpdate {
            field_name: UI_ACCESS_MODE.to_owned(),
            field_value: JsonData::String("admin_only".to_owned()),
        })
        .await
        .expect("the field update");
    let live = state.shared.config_sync.live_config.lock().await;
    assert_eq!(
        live.general_settings.get(UI_ACCESS_MODE),
        Some(&JsonValue::String("admin_only".to_owned()))
    );
    drop(live);
    let client = store.session().await.unwrap();
    let audits = client.query(AUDIT_ROWS_SQL, &[]).await.unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].get::<_, String>(0), "LiteLLM_Config");
    drop(client);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn general_settings_without_a_database_answers_db_not_connected() {
    let state = state_for(&empty_config());
    let error = state
        .shared
        .general_settings
        .get_field(UI_ACCESS_MODE)
        .await
        .expect_err("no database");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[test]
fn general_settings_ports_publish_into_the_runtime_overrides() {
    let state = state_for(&empty_config());
    let shared = &state.shared;
    let overrides = &shared.config_sync.runtime_overrides;
    shared.cost_settings.publish_setting(LitellmSettingUpdate {
        key: BLOCK_UNPRICED,
        value: JsonValue::Bool(true),
    });
    assert_eq!(overrides.get(BLOCK_UNPRICED), Some(JsonValue::Bool(true)));
    assert!(shared.cost_settings.block_unpriced());
    let team: JsonValue = serde_json::from_str(r#"{"max_budget": 5}"#).unwrap();
    shared
        .setting_publisher
        .publish(SettingKey::DefaultTeamParams, &team);
    assert_eq!(overrides.get("default_team_params"), Some(team));
    let field = UI_FIELDS[0];
    shared
        .general_settings
        .state
        .runtime
        .set_ui_litellm_field(field, JsonValue::from(80_i32));
    assert_eq!(overrides.get(field.name), Some(JsonValue::from(80_i32)));
}
