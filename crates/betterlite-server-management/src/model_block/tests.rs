#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, TimeZone as _, Utc};

use super::caller::Caller;
use super::error::{
    ADMIN_REQUIRED, BlockFailure, CONFIG_MODEL, DB_NOT_CONNECTED, STORAGE_DISABLED,
    unknown_model as unknown_model_failure,
};
use super::reload::WriteReload;
use super::request::BlockModelRequest;
use super::response::{UpdatedRow, failure};
use super::service::{BlockedState, Dependencies, set_model_blocked_status};
use super::store::{ModelBlockStore, StoreError};
use crate::model_reload::cache::ReconcileOutcome;

struct Write {
    model_id: String,
    blocked: bool,
    updated_by: String,
    updated_at: String,
}

struct FakeStore {
    connected: bool,
    rows: Mutex<BTreeMap<String, JsonObject>>,
    writes: Mutex<Vec<Write>>,
    find_fails: bool,
}

impl FakeStore {
    fn with_row(model_id: &str, blocked: bool) -> Self {
        let mut model_info = JsonObject::new();
        model_info.insert("db_model".to_owned(), Json::Bool(true));
        let mut rows = BTreeMap::new();
        rows.insert(model_id.to_owned(), row(model_id, blocked, model_info));
        Self {
            connected: true,
            rows: Mutex::new(rows),
            writes: Mutex::new(Vec::new()),
            find_fails: false,
        }
    }

    fn failing_find() -> Self {
        Self {
            connected: true,
            rows: Mutex::new(BTreeMap::new()),
            writes: Mutex::new(Vec::new()),
            find_fails: true,
        }
    }

    fn blocked(&self, model_id: &str) -> Option<bool> {
        let rows = self.rows.lock().unwrap();
        match rows.get(model_id).and_then(|found| found.get("blocked")) {
            Some(Json::Bool(blocked)) => Some(*blocked),
            Some(_) | None => None,
        }
    }

    fn write_count(&self) -> usize {
        let writes = self.writes.lock().unwrap();
        writes.len()
    }

    fn last_write(&self) -> Option<(String, bool, String, String)> {
        let writes = self.writes.lock().unwrap();
        writes.last().map(|write| {
            (
                write.model_id.clone(),
                write.blocked,
                write.updated_by.clone(),
                write.updated_at.clone(),
            )
        })
    }
}

#[async_trait]
impl ModelBlockStore for FakeStore {
    fn connected(&self) -> bool {
        self.connected
    }

    async fn find_row(&self, model_id: &str) -> Result<Option<JsonObject>, StoreError> {
        if self.find_fails {
            return Err(StoreError::Table(TableError::Database(
                DbError::NoDbConnected,
            )));
        }
        let rows = self.rows.lock().unwrap();
        Ok(rows.get(model_id).cloned())
    }

    async fn update_blocked(
        &self,
        model_id: &str,
        blocked: bool,
        updated_by: &str,
        updated_at: &str,
    ) -> Result<JsonObject, StoreError> {
        let Some(mut updated) = self.rows.lock().unwrap().get(model_id).cloned() else {
            return Err(StoreError::MissingRow);
        };
        updated.insert("blocked".to_owned(), Json::Bool(blocked));
        updated.insert("updated_by".to_owned(), Json::Text(updated_by.to_owned()));
        updated.insert("updated_at".to_owned(), Json::Text(updated_at.to_owned()));
        self.rows
            .lock()
            .unwrap()
            .insert(model_id.to_owned(), updated.clone());
        self.writes.lock().unwrap().push(Write {
            model_id: model_id.to_owned(),
            blocked,
            updated_by: updated_by.to_owned(),
            updated_at: updated_at.to_owned(),
        });
        Ok(updated)
    }
}

struct FakeReload {
    outcome: ReconcileOutcome,
    calls: usize,
}

impl FakeReload {
    fn healthy(model_id: &str) -> Self {
        Self {
            outcome: ReconcileOutcome {
                still_desired: Some(ids(&[model_id])),
                live_after: Some(ids(&[model_id])),
            },
            calls: 0,
        }
    }

    fn degraded() -> Self {
        Self {
            outcome: ReconcileOutcome {
                still_desired: Some(ids(&["m1"])),
                live_after: Some(ids(&[])),
            },
            calls: 0,
        }
    }

    // The route's PodReload with no serving router: clear_cache answers the empty outcome.
    fn without_a_router() -> Self {
        Self {
            outcome: ReconcileOutcome::default(),
            calls: 0,
        }
    }
}

#[async_trait]
impl WriteReload for FakeReload {
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        self.calls = self.calls.saturating_add(1);
        self.outcome.clone()
    }
}

fn ids(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

// The clock the route passes in, pinned so the stored updated_at is an exact value.
fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2024, 1, 2, 3, 4, 5).unwrap()
}

fn row(model_id: &str, blocked: bool, model_info: JsonObject) -> JsonObject {
    let mut found = JsonObject::new();
    found.insert("model_id".to_owned(), Json::Text(model_id.to_owned()));
    found.insert("blocked".to_owned(), Json::Bool(blocked));
    found.insert("model_info".to_owned(), Json::Object(model_info));
    found
}

fn request(model_id: &str) -> BlockModelRequest {
    BlockModelRequest {
        model_id: model_id.to_owned(),
    }
}

fn admin() -> Caller<'static> {
    Caller {
        user_id: Some("admin-user"),
        is_proxy_admin: true,
    }
}

fn ordinary_user() -> Caller<'static> {
    Caller {
        user_id: Some("plain-user"),
        is_proxy_admin: false,
    }
}

fn proxy_failure(failure: BlockFailure) -> Box<ProxyException> {
    match failure {
        BlockFailure::Proxy(exception) => exception,
        BlockFailure::DatabaseNotConnected => {
            panic!("expected a ProxyException, got the no-database HTTPException")
        }
    }
}

#[tokio::test]
async fn model_block() {
    let store = FakeStore::with_row("m1", false);
    let mut reload = FakeReload::healthy("m1");
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let updated = set_model_blocked_status(
        &request("m1"),
        &admin(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap();

    assert_eq!(updated.get("model_id"), Some(&Json::Text("m1".to_owned())));
    assert_eq!(updated.get("blocked"), Some(&Json::Bool(true)));
    assert_eq!(
        updated.get("updated_by"),
        Some(&Json::Text("admin-user".to_owned()))
    );
    assert_eq!(store.blocked("m1"), Some(true));
    assert_eq!(store.write_count(), 1);
    let (model_id, blocked, updated_by, updated_at) = store.last_write().unwrap();
    assert_eq!(model_id, "m1");
    assert!(blocked);
    assert_eq!(updated_by, "admin-user");
    assert_eq!(updated_at, "2024-01-02T03:04:05.000");
    assert_eq!(reload.calls, 1);
}

#[tokio::test]
async fn model_unblock() {
    let store = FakeStore::with_row("m1", true);
    let mut reload = FakeReload::healthy("m1");
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let updated = set_model_blocked_status(
        &request("m1"),
        &admin(),
        BlockedState::Unblocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap();

    assert_eq!(updated.get("blocked"), Some(&Json::Bool(false)));
    assert_eq!(store.blocked("m1"), Some(false));
    assert_eq!(store.write_count(), 1);
    let (model_id, blocked, updated_by, updated_at) = store.last_write().unwrap();
    assert_eq!(model_id, "m1");
    assert!(!blocked);
    assert_eq!(updated_by, "admin-user");
    assert_eq!(updated_at, "2024-01-02T03:04:05.000");
}

#[tokio::test]
async fn unknown_model() {
    let store = FakeStore::with_row("m1", false);
    let mut reload = FakeReload::healthy("m1");
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let failure = set_model_blocked_status(
        &request("ghost"),
        &admin(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap_err();
    let exception = proxy_failure(failure);

    assert_eq!(exception.message, "Model ghost not found on proxy.");
    assert_eq!(exception.error_type, "not_found_error");
    assert_eq!(exception.param, None);
    assert_eq!(exception.code, "404");
    assert_eq!(store.write_count(), 0);
    assert_eq!(reload.calls, 0);
}

#[tokio::test]
async fn db_success_reload_fails() {
    let store = FakeStore::with_row("m1", false);
    let mut reload = FakeReload::degraded();
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let failure = set_model_blocked_status(
        &request("m1"),
        &admin(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap_err();
    let exception = proxy_failure(failure);

    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.code, "500");
    assert!(
        exception
            .message
            .starts_with("Model blocked was saved to the database, but ")
    );
    assert!(exception.message.contains("m1"));
    // the write happened before the reload, and a degraded reload never rolls it back
    assert_eq!(store.blocked("m1"), Some(true));
    assert_eq!(store.write_count(), 1);
    assert_eq!(reload.calls, 1);
}

#[tokio::test]
async fn db_success_reload_fails_unblocked() {
    let store = FakeStore::with_row("m1", true);
    let mut reload = FakeReload::degraded();
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let failure = set_model_blocked_status(
        &request("m1"),
        &admin(),
        BlockedState::Unblocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap_err();
    let exception = proxy_failure(failure);

    assert_eq!(exception.error_type, "internal_server_error");
    assert!(
        exception
            .message
            .starts_with("Model unblocked was saved to the database, but ")
    );
    // the unblocked write survives the degraded reload too
    assert_eq!(store.blocked("m1"), Some(false));
    assert_eq!(store.write_count(), 1);
}

// The production route reloads with no serving router, so clear_cache answers the empty outcome and the verdict is always degraded.
#[tokio::test]
async fn no_serving_router_degrades_the_saved_write() {
    let store = FakeStore::with_row("m1", false);
    let mut reload = FakeReload::without_a_router();
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let failure = set_model_blocked_status(
        &request("m1"),
        &admin(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap_err();
    let exception = proxy_failure(failure);

    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.code, "500");
    assert!(
        exception
            .message
            .starts_with("Model blocked was saved to the database, but ")
    );
    assert!(exception.message.contains("m1"));
    assert_eq!(store.blocked("m1"), Some(true));
    assert_eq!(store.write_count(), 1);
}

#[tokio::test]
async fn database_not_connected() {
    let store = FakeStore {
        connected: false,
        rows: Mutex::new(BTreeMap::new()),
        writes: Mutex::new(Vec::new()),
        find_fails: false,
    };
    let mut reload = FakeReload::healthy("m1");
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: false,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let failure = set_model_blocked_status(
        &request("m1"),
        &ordinary_user(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap_err();

    match failure {
        BlockFailure::DatabaseNotConnected => {}
        BlockFailure::Proxy(exception) => {
            panic!("expected the no-database HTTPException, got {exception:?}")
        }
    }
}

#[tokio::test]
async fn storage_disabled_precedes_role() {
    let store = FakeStore::with_row("m1", false);
    let mut reload = FakeReload::healthy("m1");
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: false,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let failure = set_model_blocked_status(
        &request("m1"),
        &ordinary_user(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap_err();
    let exception = proxy_failure(failure);

    assert_eq!(exception.message, STORAGE_DISABLED);
    assert_eq!(exception.error_type, "validation_error");
    assert_eq!(exception.code, "400");
}

#[tokio::test]
async fn admin_required() {
    let store = FakeStore::with_row("m1", false);
    let mut reload = FakeReload::healthy("m1");
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let failure = set_model_blocked_status(
        &request("m1"),
        &ordinary_user(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap_err();
    let exception = proxy_failure(failure);

    assert_eq!(exception.message, ADMIN_REQUIRED);
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("blocked"));
    assert_eq!(exception.code, "403");
    assert_eq!(store.write_count(), 0);
}

#[tokio::test]
async fn config_model_refused() {
    let store = FakeStore::with_row("m1", false);
    let mut reload = FakeReload::healthy("m1");
    let config_models = vec!["cfg-model".to_owned()];
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let failure = set_model_blocked_status(
        &request("cfg-model"),
        &admin(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap_err();
    let exception = proxy_failure(failure);

    assert_eq!(exception.message, CONFIG_MODEL);
    assert_eq!(exception.error_type, "validation_error");
    assert_eq!(exception.code, "400");
    assert_eq!(store.write_count(), 0);
}

#[tokio::test]
async fn store_failure_is_internal() {
    let store = FakeStore::failing_find();
    let mut reload = FakeReload::healthy("m1");
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };

    let failure = set_model_blocked_status(
        &request("m1"),
        &admin(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap_err();
    let exception = proxy_failure(failure);

    assert_eq!(
        exception.message,
        "Error updating model blocked status: No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.code, "500");
    assert_eq!(reload.calls, 0);
}

#[tokio::test]
async fn admin_user_id_defaults() {
    let store = FakeStore::with_row("m1", false);
    let mut reload = FakeReload::healthy("m1");
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };
    let service_account = Caller {
        user_id: None,
        is_proxy_admin: true,
    };

    let updated = set_model_blocked_status(
        &request("m1"),
        &service_account,
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap();

    assert_eq!(
        updated.get("updated_by"),
        Some(&Json::Text(LITELLM_PROXY_ADMIN_NAME.to_owned()))
    );
}

#[tokio::test]
async fn empty_user_id_defaults() {
    let store = FakeStore::with_row("m1", false);
    let mut reload = FakeReload::healthy("m1");
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: None,
        now: fixed_now(),
    };
    let blank_caller = Caller {
        user_id: Some(""),
        is_proxy_admin: true,
    };

    let updated = set_model_blocked_status(
        &request("m1"),
        &blank_caller,
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap();

    assert_eq!(
        updated.get("updated_by"),
        Some(&Json::Text(LITELLM_PROXY_ADMIN_NAME.to_owned()))
    );
}

#[tokio::test]
async fn environment_inactive_row_is_not_reported_missing() {
    let mut model_info = JsonObject::new();
    model_info.insert(
        "supported_environments".to_owned(),
        Json::List(vec![Json::Text("development".to_owned())]),
    );
    let mut rows = BTreeMap::new();
    rows.insert("m1".to_owned(), row("m1", false, model_info));
    let store = FakeStore {
        connected: true,
        rows: Mutex::new(rows),
        writes: Mutex::new(Vec::new()),
        find_fails: false,
    };
    let mut reload = FakeReload::degraded();
    let config_models: Vec<String> = Vec::new();
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: true,
        config_model_ids: &config_models,
        catalog: None,
        environment: Some("production"),
        now: fixed_now(),
    };

    let updated = set_model_blocked_status(
        &request("m1"),
        &admin(),
        BlockedState::Blocked,
        &dependencies,
        &mut reload,
    )
    .await
    .unwrap();

    assert_eq!(updated.get("blocked"), Some(&Json::Bool(true)));
    assert_eq!(store.blocked("m1"), Some(true));
}

// The route's Ok branch: UpdatedRow renders the 200 and the row body the caller receives.
#[tokio::test]
async fn success_answers_200_with_the_row_json() {
    let mut row = JsonObject::new();
    row.insert("model_id".to_owned(), Json::Text("m1".to_owned()));
    row.insert("blocked".to_owned(), Json::Bool(true));

    let response = UpdatedRow::from(row.clone()).into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let written: JsonObject = serde_json::from_slice(&body).unwrap();
    assert_eq!(written, row);
}

#[tokio::test]
async fn failure_answers_the_proxy_exception_status_and_error_object() {
    let exception = proxy_failure(unknown_model_failure("ghost"));
    let response = failure(BlockFailure::Proxy(exception));

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let written: Json = serde_json::from_slice(&body).unwrap();
    let expected: Json = serde_json::from_str(
        r#"{"error":{"message":"Model ghost not found on proxy.","type":"not_found_error","param":null,"code":"404"}}"#,
    )
    .unwrap();
    assert_eq!(written, expected);
}

#[tokio::test]
async fn failure_answers_the_database_not_connected_detail() {
    let response = failure(BlockFailure::DatabaseNotConnected);

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let written: Json = serde_json::from_slice(&body).unwrap();
    let mut detail = JsonObject::new();
    detail.insert("error".to_owned(), Json::Text(DB_NOT_CONNECTED.to_owned()));
    let mut expected = JsonObject::new();
    expected.insert("detail".to_owned(), Json::Object(detail));
    assert_eq!(written, Json::Object(expected));
}
