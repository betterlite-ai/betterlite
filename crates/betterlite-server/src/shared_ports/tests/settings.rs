use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;

use super::support::{Overlay, SettingsFakes, config_field_state, settings_fakes, value};
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldUpdate, GeneralSettingsStore as _,
};
use crate::proxy_config_state::error::ConfigStateError;
use crate::shared_ports::settings::ProxySettingsStore;

const PASSTHROUGH: &str = "pass_through_endpoints";
const PASSTHROUGH_LIST: &str = r#"[{"path": "/bria", "target": "https://example.test"}]"#;

fn store(fakes: &SettingsFakes, general: &str) -> ProxySettingsStore {
    let overlay = Arc::clone(&fakes.overlay);
    ProxySettingsStore {
        state: config_field_state(fakes, general),
        overlay,
    }
}

fn update(source: &str) -> ConfigFieldUpdate {
    ConfigFieldUpdate {
        field_name: PASSTHROUGH.to_owned(),
        field_value: serde_json::from_str(source).expect("the row value"),
    }
}

#[tokio::test]
async fn settings_get_reads_a_resource_list_from_the_row() {
    let fakes = settings_fakes(true, Overlay::working());
    fakes.rows.set(
        "general_settings",
        value(
            r#"{"pass_through_endpoints": [{"path": "/bria", "target": "https://example.test"}]}"#,
        ),
    );
    let info = store(&fakes, "{}")
        .get_field(PASSTHROUGH)
        .await
        .expect("the stored list");
    assert_eq!(info.field_name, PASSTHROUGH);
    let JsonData::Array(items) = &info.field_value else {
        panic!("a resource list");
    };
    assert_eq!(items.len(), 1);
    let JsonData::Object(entries) = &items[0] else {
        panic!("an endpoint object");
    };
    assert_eq!(
        entries.get("path"),
        Some(&JsonData::String("/bria".to_owned()))
    );
}

#[tokio::test]
async fn settings_update_forwards_the_row_write() {
    let fakes = settings_fakes(true, Overlay::working());
    store(&fakes, "{}")
        .update_field(update(PASSTHROUGH_LIST))
        .await
        .expect("the write");
    let inserted = fakes.store.inserted_rows();
    assert_eq!(inserted.len(), 1);
    assert_eq!(inserted[0].0, "general_settings");
    let served = fakes.overlay.served_lists();
    assert_eq!(served.len(), 1);
    assert_eq!(served[0].len(), 1);
}

#[tokio::test]
async fn settings_update_pass_through_database_unavailable_answers_503() {
    let fakes = settings_fakes(true, Overlay::unavailable());
    let error = store(&fakes, "{}")
        .update_field(update(PASSTHROUGH_LIST))
        .await
        .expect_err("the overlay is down");
    assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        error.detail,
        service_unavailable_error(&Chain::default()).message
    );
    assert_eq!(fakes.store.inserted_rows().len(), 1);
}

#[tokio::test]
async fn settings_update_pass_through_reload_failure_answers_500() {
    let fakes = settings_fakes(true, Overlay::reloading());
    let error = store(&fakes, "{}")
        .update_field(update(PASSTHROUGH_LIST))
        .await
        .expect_err("the overlay refuses");
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error.detail, "Internal server error");
    assert_eq!(fakes.store.inserted_rows().len(), 1);
}

#[tokio::test]
async fn settings_update_database_transport_failure_answers_503() {
    let fakes = settings_fakes(true, Overlay::working());
    fakes.store.fail(ConfigStateError::Database {
        source: DbError::NoDbConnected,
    });
    let error = store(&fakes, "{}")
        .update_field(update(PASSTHROUGH_LIST))
        .await
        .expect_err("the store is down");
    assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        error.detail,
        service_unavailable_error(&Chain::default()).message
    );
}

#[tokio::test]
async fn settings_update_database_logic_failure_answers_500() {
    let fakes = settings_fakes(true, Overlay::working());
    fakes.store.fail(ConfigStateError::Database {
        source: DbError::CreateNull,
    });
    let error = store(&fakes, "{}")
        .update_field(update(PASSTHROUGH_LIST))
        .await
        .expect_err("the row cannot be created");
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error.detail, "Internal server error");
}

#[tokio::test]
async fn settings_without_a_database_answers_400() {
    let fakes = settings_fakes(false, Overlay::working());
    let settings = store(&fakes, "{}");
    let get = settings
        .get_field(PASSTHROUGH)
        .await
        .expect_err("no database");
    assert_eq!(get.status, StatusCode::BAD_REQUEST);
    assert_eq!(get.detail, CommonProxyErrors::DbNotConnectedError.as_str());
    let write = settings
        .update_field(update(PASSTHROUGH_LIST))
        .await
        .expect_err("no database");
    assert_eq!(write.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        write.detail,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn settings_update_maps_a_config_owned_refusal_to_400() {
    let fakes = settings_fakes(true, Overlay::working());
    let refused = store(&fakes, r#"{"max_parallel_requests": 5}"#)
        .update_field(ConfigFieldUpdate {
            field_name: "max_parallel_requests".to_owned(),
            field_value: JsonData::Number(serde_json::Number::from(7_i32)),
        })
        .await
        .expect_err("the file owns the key");
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(refused.detail.contains("max_parallel_requests"));
    assert!(fakes.store.inserted_rows().is_empty());
}
