#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Extension;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_spend::budget_api::row::BudgetRow;
use betterlite_server_spend::budget_api::store::{BudgetStore, BudgetStoreError};
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::http;
use super::state::BudgetApiState;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::auth::route_match::admit;

struct StubStore;

// The row every route answers, decoded the way the postgres store decodes a stored row.
fn stored() -> BudgetRow {
    BudgetRow::decode_row(
        r#"{"budget_id":"b1","max_budget":5.0,"created_at":"2030-01-01T00:00:00+00:00","created_by":"seed","updated_at":"2030-01-01T00:00:00+00:00","updated_by":"seed"}"#,
    )
    .unwrap()
}

#[async_trait]
impl BudgetStore for StubStore {
    async fn create(
        &self,
        _values: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BudgetStoreError> {
        Ok(stored())
    }

    async fn update(
        &self,
        _budget_id: &str,
        _values: BTreeMap<String, JsonData>,
    ) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(Some(stored()))
    }

    async fn find_one(&self, _budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(Some(stored()))
    }

    async fn find_many(&self, _budget_ids: &[String]) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        Ok(vec![stored()])
    }

    async fn list(&self) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        Ok(vec![stored()])
    }

    async fn delete(&self, _budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(Some(stored()))
    }
}

fn mounted() -> Router {
    http::mount(Arc::new(BudgetApiState {
        store: Some(Arc::new(StubStore)),
        reset: BudgetResetSettings::default(),
        database: TimeZoneDatabase::none(),
    }))
}

async fn send(router: Router, method: Method, path: &str, body: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[derive(Deserialize)]
struct RowId {
    budget_id: Option<String>,
}

#[derive(Deserialize)]
struct Descriptor {
    field_name: String,
}

#[derive(Deserialize)]
struct DetailBody {
    detail: String,
}

#[tokio::test]
async fn create_answers_the_stored_row() {
    let (status, body) = send(
        mounted().layer(Extension(master_caller())),
        Method::POST,
        "/budget/new",
        r#"{"budget_id":"b1","max_budget":5}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        BudgetRow::decode_row(&body).unwrap().budget_id.as_deref(),
        Some("b1")
    );
}

#[tokio::test]
async fn update_answers_the_stored_row() {
    let (status, body) = send(
        mounted().layer(Extension(master_caller())),
        Method::POST,
        "/budget/update",
        r#"{"budget_id":"b1","max_budget":6}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        BudgetRow::decode_row(&body).unwrap().budget_id.as_deref(),
        Some("b1")
    );
}

#[tokio::test]
async fn info_answers_the_found_rows() {
    let (status, body) = send(
        mounted().layer(Extension(master_caller())),
        Method::POST,
        "/budget/info",
        r#"{"budgets":["b1"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows: Vec<RowId> = serde_json::from_str(&body).unwrap();
    assert_eq!(rows[0].budget_id.as_deref(), Some("b1"));
}

#[tokio::test]
async fn settings_answers_the_descriptors() {
    let (status, body) = send(
        mounted().layer(Extension(master_caller())),
        Method::GET,
        "/budget/settings?budget_id=b1",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let descriptors: Vec<Descriptor> = serde_json::from_str(&body).unwrap();
    assert_eq!(descriptors[0].field_name, "max_budget");
}

#[tokio::test]
async fn list_answers_the_rows() {
    let (status, body) = send(
        mounted().layer(Extension(master_caller())),
        Method::GET,
        "/budget/list",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows: Vec<RowId> = serde_json::from_str(&body).unwrap();
    assert_eq!(rows[0].budget_id.as_deref(), Some("b1"));
}

#[rstest]
#[case::malformed("not-json")]
#[case::wrong_type(r#"{"budget_id":5}"#)]
#[tokio::test]
async fn unreadable_bodies_answer_422(#[case] payload: &str) {
    let (status, body) = send(
        mounted().layer(Extension(master_caller())),
        Method::POST,
        "/budget/new",
        payload,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let detail: DetailBody = serde_json::from_str(&body).unwrap();
    assert!(!detail.detail.is_empty());
}

// FastAPI parses model_max_budget into BudgetConfig before the handler, so a wrong-typed entry is a 422.
#[rstest]
#[case::create("/budget/new")]
#[case::update("/budget/update")]
#[tokio::test]
async fn a_wrong_typed_model_budget_answers_422(#[case] path: &str) {
    let (status, body) = send(
        mounted().layer(Extension(master_caller())),
        Method::POST,
        path,
        r#"{"budget_id":"b1","model_max_budget":{"gpt-4o":{"tpm_limit":"many"}}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let detail: DetailBody = serde_json::from_str(&body).unwrap();
    assert!(detail.detail.contains("tpm_limit"));
}

#[tokio::test]
async fn a_missing_budget_id_answers_422() {
    let (status, body) = send(
        mounted().layer(Extension(master_caller())),
        Method::GET,
        "/budget/settings",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let detail: DetailBody = serde_json::from_str(&body).unwrap();
    assert_eq!(detail.detail, "budget_id: field required");
}

// The middleware always attaches the caller; without one the shared missing-caller answer is the internal 500 body.
#[tokio::test]
async fn a_missing_caller_answers_the_internal_error_body() {
    let (status, body) = send(mounted(), Method::GET, "/budget/list", "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, "Internal Server Error");
}

// LiteLLM's route table names only the two GET paths, so the route match stage admits all six budget paths.
#[rstest]
#[case::create("/budget/new", "POST")]
#[case::update("/budget/update", "POST")]
#[case::info("/budget/info", "POST")]
#[case::delete("/budget/delete", "POST")]
#[case::settings("/budget/settings", "GET")]
#[case::list("/budget/list", "GET")]
fn the_route_match_admits_the_budget_paths(#[case] path: &str, #[case] method: &str) {
    admit(path, method).unwrap();
}
