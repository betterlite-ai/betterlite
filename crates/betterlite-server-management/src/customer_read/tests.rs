#![cfg(test)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::{Future, ready};
use std::mem::take;
use std::sync::Mutex;
use std::sync::PoisonError;

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_analytics::daily_metrics::DailySpendMetadata;
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use rstest::rstest;
use rust_decimal::Decimal;

use super::CUSTOMER_READ_ROUTES;
use super::CustomerDailyActivityQuery;
use super::CustomerDailyActivityRequest;
use super::CustomerDailyActivityService;
use super::CustomerReadEndpoint;
use super::customer_daily_activity;
use super::error::{CustomerActivityError, CustomerCaught, CustomerReadError, StoreError};
use super::query::{CustomerQueryError, END_USER_ID_PARAM, QueryIssue, decode_info};
use super::scope::{CustomerAliasStore, EndUserAliasRow, customer_daily_activity_scope};
use super::service::{end_user_info, list_end_users};
use super::store::CustomerReadStore;
use crate::customer_create::rows::CustomerResponse;
use crate::organization_activity::DailyActivityFailure;
use crate::organization_read::request::RequestValidationError;
use crate::team_activity::scope::split_team_filter;

#[derive(Clone, Debug, PartialEq, Eq)]
enum StoreCall {
    Find(String),
    List,
    Aliases(Option<Vec<String>>),
}

struct ScriptStore {
    customer: Mutex<Option<CustomerResponse>>,
    listed: Mutex<Vec<CustomerResponse>>,
    aliases: Mutex<Vec<EndUserAliasRow>>,
    failure: Mutex<Option<StoreError>>,
    calls: Mutex<Vec<StoreCall>>,
}

impl ScriptStore {
    const fn new() -> Self {
        Self {
            customer: Mutex::new(None),
            listed: Mutex::new(Vec::new()),
            aliases: Mutex::new(Vec::new()),
            failure: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn with_customer(self, row: CustomerResponse) -> Self {
        *self.customer.lock().unwrap() = Some(row);
        self
    }

    fn with_list(self, rows: Vec<CustomerResponse>) -> Self {
        *self.listed.lock().unwrap() = rows;
        self
    }

    fn with_aliases(self, rows: Vec<EndUserAliasRow>) -> Self {
        *self.aliases.lock().unwrap() = rows;
        self
    }

    fn record(&self, call: StoreCall) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<StoreCall> {
        self.calls.lock().unwrap().clone()
    }

    fn next_failure(&self) -> Option<StoreError> {
        self.failure.lock().unwrap().take()
    }

    fn find(&self, end_user_id: &str) -> Result<Option<CustomerResponse>, StoreError> {
        self.record(StoreCall::Find(end_user_id.to_owned()));
        if let Some(error) = self.next_failure() {
            return Err(error);
        }
        Ok(self
            .customer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take())
    }

    fn list(&self) -> Result<Vec<CustomerResponse>, StoreError> {
        self.record(StoreCall::List);
        if let Some(error) = self.next_failure() {
            return Err(error);
        }
        Ok(take(
            &mut *self.listed.lock().unwrap_or_else(PoisonError::into_inner),
        ))
    }

    fn read_aliases(&self, ids: Option<&[String]>) -> Result<Vec<EndUserAliasRow>, StoreError> {
        self.record(StoreCall::Aliases(ids.map(<[String]>::to_vec)));
        if let Some(error) = self.next_failure() {
            return Err(error);
        }
        let rows = take(&mut *self.aliases.lock().unwrap_or_else(PoisonError::into_inner));
        let Some(requested) = ids else {
            return Ok(rows);
        };
        if requested.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: BTreeSet<&str> = requested.iter().map(String::as_str).collect();
        Ok(rows
            .into_iter()
            .filter(|row| wanted.contains(row.user_id.as_str()))
            .collect())
    }
}

impl CustomerReadStore for ScriptStore {
    fn find_customer(
        &self,
        end_user_id: &str,
    ) -> impl Future<Output = Result<Option<CustomerResponse>, StoreError>> + Send {
        ready(self.find(end_user_id))
    }

    fn list_customers(
        &self,
    ) -> impl Future<Output = Result<Vec<CustomerResponse>, StoreError>> + Send {
        ready(self.list())
    }
}

impl CustomerAliasStore for ScriptStore {
    fn end_user_aliases(
        &self,
        end_user_ids: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<EndUserAliasRow>, StoreError>> + Send {
        ready(self.read_aliases(end_user_ids))
    }
}

#[derive(Clone, Copy)]
enum ActivityOutcome {
    Page,
    Failed,
}

struct FakeActivity {
    outcome: ActivityOutcome,
    calls: Mutex<Vec<CustomerDailyActivityRequest>>,
}

impl FakeActivity {
    const fn new(outcome: ActivityOutcome) -> Self {
        Self {
            outcome,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn request(&self) -> CustomerDailyActivityRequest {
        self.calls.lock().unwrap().first().unwrap().clone()
    }
}

impl CustomerDailyActivityService for FakeActivity {
    fn customer_page(
        &self,
        request: CustomerDailyActivityRequest,
    ) -> impl Future<Output = Result<DailySpendPage, DailyActivityFailure>> + Send {
        self.calls.lock().unwrap().push(request);
        let outcome = match self.outcome {
            ActivityOutcome::Page => Ok(DailySpendPage {
                results: Vec::new(),
                metadata: DailySpendMetadata::default(),
            }),
            ActivityOutcome::Failed => Err(DailyActivityFailure::Failed {
                message: "the daily activity read failed".to_owned(),
            }),
        };
        ready(outcome)
    }
}

fn customer(user_id: &str) -> CustomerResponse {
    CustomerResponse {
        user_id: user_id.to_owned(),
        blocked: PydanticBool(false),
        alias: None,
        spend: Decimal::ZERO,
        allowed_model_region: None,
        default_model: None,
        budget_id: None,
        litellm_budget_table: None,
        object_permission_id: None,
        object_permission: None,
    }
}

fn alias(user_id: &str, name: Option<&str>) -> EndUserAliasRow {
    EndUserAliasRow {
        user_id: user_id.to_owned(),
        alias: name.map(str::to_owned),
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn customer_query() -> CustomerDailyActivityQuery {
    CustomerDailyActivityQuery::default()
}

#[test]
fn six_aliases_and_legacy_schema_visibility() {
    let rows: Vec<(&str, CustomerReadEndpoint, bool)> = CUSTOMER_READ_ROUTES
        .into_iter()
        .map(|route| (route.path, route.endpoint, route.documented))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("/customer/info", CustomerReadEndpoint::Info, true),
            ("/end_user/info", CustomerReadEndpoint::Info, false),
            ("/customer/list", CustomerReadEndpoint::List, true),
            ("/end_user/list", CustomerReadEndpoint::List, false),
            (
                "/customer/daily/activity",
                CustomerReadEndpoint::DailyActivity,
                true
            ),
            (
                "/end_user/daily/activity",
                CustomerReadEndpoint::DailyActivity,
                false
            ),
        ]
    );
}

#[tokio::test]
async fn info_missing_query422() {
    let missing = decode_info(None).unwrap_err();
    let expected_missing = RequestValidationError::MissingQuery {
        parameter: END_USER_ID_PARAM,
    };
    assert_eq!(missing, expected_missing);
    assert_eq!(decode_info(Some("")).unwrap_err(), expected_missing);
    assert_eq!(
        decode_info(Some("end_user_id=sarah+connor")).unwrap(),
        "sarah connor"
    );
    assert_eq!(
        decode_info(Some("end_user_id=first&end_user_id=second")).unwrap(),
        "second"
    );
    assert_eq!(decode_info(Some("end_user_id=")).unwrap(), "");
    let response = RequestValidationError::MissingQuery {
        parameter: END_USER_ID_PARAM,
    }
    .into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let expected = br#"{"detail":[{"type":"missing","loc":["query","end_user_id"],"msg":"Field required","input":null}]}"#;
    assert_eq!(body.as_ref(), expected.as_slice());
}

#[tokio::test]
async fn query_error_422_detail() {
    let error = CustomerQueryError::from(vec![QueryIssue::integer("page", "x")]);
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let expected = br#"{"detail":[{"type":"int_parsing","loc":["query","page"],"msg":"Input should be a valid integer, unable to parse string as an integer","input":"x"}]}"#;
    assert_eq!(body.as_ref(), expected.as_slice());
}

#[tokio::test]
async fn info_no_db500() {
    let error = end_user_info::<ScriptStore>(None, "u-1").await.unwrap_err();
    assert!(matches!(
        error,
        CustomerReadError::DatabaseNotConnected { status: 500 }
    ));
    let CustomerCaught::Http {
        status_code,
        detail,
    } = error.caught()
    else {
        panic!("info's missing database is an http failure");
    };
    assert_eq!(status_code, 500);
    assert_eq!(detail, CommonProxyErrors::DbNotConnectedError.as_str());
}

#[tokio::test]
async fn info_missing_row404_all_fields() {
    let store = ScriptStore::new();
    let error = end_user_info(Some(&store), "u-404").await.unwrap_err();
    assert_eq!(store.calls(), vec![StoreCall::Find("u-404".to_owned())]);
    assert_eq!(error.to_string(), "End User Id=u-404 does not exist in db");
    let CustomerCaught::Proxy(exception) = error.caught() else {
        panic!("info's missing row is a proxy exception");
    };
    assert_eq!(exception.message, "End User Id=u-404 does not exist in db");
    assert_eq!(exception.error_type, "not_found");
    assert_eq!(exception.param, Some("end_user_id".to_owned()));
    assert_eq!(exception.code, "404");
    assert_eq!(exception.openai_code, Some("404".to_owned()));
    assert!(exception.headers.is_empty());
}

#[tokio::test]
async fn info_relations_and_response_field_projection() {
    let stored = r#"{"user_id":"u-1","blocked":false,"alias":"ali","spend":1.5,
        "allowed_model_region":null,"default_model":"gpt-4o","budget_id":"b-1",
        "litellm_budget_table":{"budget_id":"b-1","max_budget":5,
            "budget_reset_at":"2030-01-01T00:00:00","created_at":"2026-01-01T00:00:00"},
        "object_permission_id":"p-1","object_permission":{"object_permission_id":"p-1","mcp_servers":["srv"]},
        "unknown_extra":true}"#;
    let row: CustomerResponse = serde_json::from_str(stored).unwrap();
    assert_eq!(row.alias.as_deref(), Some("ali"));
    assert_eq!(row.spend, Decimal::new(15, 1));
    assert!(row.litellm_budget_table.is_some());
    assert!(row.object_permission.is_some());
    let store = ScriptStore::new().with_customer(row.clone());
    assert_eq!(end_user_info(Some(&store), "u-1").await.unwrap(), row);
    let encoded = serde_json::to_string(&row).unwrap();
    assert!(!encoded.contains("unknown_extra"));
    assert!(encoded.contains("\"alias\":\"ali\""));
    assert!(encoded.contains("\"budget_reset_at\":\"2030-01-01T00:00:00Z\""));
    assert!(encoded.contains("\"object_permission\":{"));
}

#[rstest]
#[case::admin("proxy_admin")]
#[case::viewer("proxy_admin_viewer")]
#[tokio::test]
async fn list_admin_and_view_only(#[case] role: &str) {
    let store = ScriptStore::new().with_list(vec![customer("u-1"), customer("u-2")]);
    let rows = list_end_users(Some(&store), Some(role)).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].user_id, "u-2");
    assert_eq!(store.calls(), vec![StoreCall::List]);
}

#[rstest]
#[case::missing_role(None)]
#[case::internal_user(Some("internal_user"))]
#[case::team(Some("team"))]
#[case::customer(Some("customer"))]
#[case::unknown_role(Some("proxy_admin_typo"))]
#[tokio::test]
async fn list_role_denial_before_db401(#[case] role: Option<&str>) {
    let store = ScriptStore::new();
    let error = list_end_users(Some(&store), role).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Admin-only endpoint. Your user role={}",
            role.unwrap_or("None")
        )
    );
    let CustomerCaught::Http {
        status_code,
        detail,
    } = error.caught()
    else {
        panic!("list's denied role is an http failure");
    };
    assert_eq!(status_code, 401);
    assert_eq!(
        detail,
        format!(
            "Admin-only endpoint. Your user role={}",
            role.unwrap_or("None")
        )
    );
    assert!(store.calls().is_empty());
    let no_db = list_end_users::<ScriptStore>(None, role).await.unwrap_err();
    assert!(matches!(no_db, CustomerReadError::AdminOnly { .. }));
}

#[tokio::test]
async fn list_no_db400() {
    let error = list_end_users::<ScriptStore>(None, Some("proxy_admin"))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CustomerReadError::DatabaseNotConnected { status: 400 }
    ));
    let CustomerCaught::Http {
        status_code,
        detail,
    } = error.caught()
    else {
        panic!("list's missing database is an http failure");
    };
    assert_eq!(status_code, 400);
    assert_eq!(detail, CommonProxyErrors::DbNotConnectedError.as_str());
}

#[tokio::test]
async fn list_all_rows_no_route_pagination() {
    let store =
        ScriptStore::new().with_list(vec![customer("u-1"), customer("u-2"), customer("u-3")]);
    let rows = list_end_users(Some(&store), Some("proxy_admin_viewer"))
        .await
        .unwrap();
    let ids: Vec<&str> = rows.iter().map(|row| row.user_id.as_str()).collect();
    assert_eq!(ids, vec!["u-1", "u-2", "u-3"]);
    assert_eq!(store.calls(), vec![StoreCall::List]);
}

#[test]
fn info_list_exception_log_and_mapper() {
    let db = CustomerReadError::DatabaseNotConnected { status: 500 };
    assert!(matches!(
        db.caught(),
        CustomerCaught::Http {
            status_code: 500,
            ..
        }
    ));
    let denied = CustomerReadError::AdminOnly {
        role: "internal_user".to_owned(),
    };
    let CustomerCaught::Http {
        status_code,
        detail,
    } = denied.caught()
    else {
        panic!("a denied role is an http failure");
    };
    assert_eq!(status_code, 401);
    assert_eq!(detail, "Admin-only endpoint. Your user role=internal_user");
    let missing = CustomerReadError::MissingEndUser {
        end_user_id: "u".to_owned(),
    };
    let CustomerCaught::Proxy(exception) = missing.caught() else {
        panic!("a missing row is a proxy exception");
    };
    assert_eq!(exception.code, "404");
    let decode = StoreError::Decode(serde_json::from_str::<CustomerResponse>("{").unwrap_err());
    let CustomerCaught::Failure {
        message,
        status_code: failure_status,
    } = CustomerReadError::Store(decode).caught()
    else {
        panic!("a store fault is handled by handle_exception_on_proxy");
    };
    assert_eq!(message, "the stored customer row is not a readable record");
    assert_eq!(failure_status, None);
}

#[rstest]
#[case::admin("proxy_admin")]
#[case::viewer("proxy_admin_viewer")]
#[tokio::test]
async fn activity_admin_and_view_only_no_self_bypass(#[case] role: &str) {
    let store = ScriptStore::new().with_aliases(vec![alias("u-1", Some("Alice"))]);
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let mut query = customer_query();
    query.end_user_ids = Some("u-1".to_owned());
    customer_daily_activity(Some(&store), Some(role), query, &activity)
        .await
        .unwrap();
    let request = activity.request();
    assert_eq!(request.entity_ids, Some(strings(&["u-1"])));
    assert_eq!(
        request.entity_metadata.get("u-1"),
        Some(&Some("Alice".to_owned()))
    );
    let mut own = customer_query();
    own.end_user_ids = Some("caller-1".to_owned());
    let error = customer_daily_activity(Some(&store), Some("customer"), own, &activity)
        .await
        .unwrap_err();
    assert!(matches!(error, CustomerActivityError::AdminOnly { .. }));
    assert_eq!(activity.call_count(), 1);
}

#[tokio::test]
async fn activity_denial_before_db401() {
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let error = customer_daily_activity::<ScriptStore, FakeActivity>(
        None,
        Some("internal_user"),
        customer_query(),
        &activity,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, CustomerActivityError::AdminOnly { .. }));
    assert_eq!(error.status_code(), 401);
    assert_eq!(
        error.detail_message(),
        Some("Admin-only endpoint. Your user role=internal_user".to_owned())
    );
    assert_eq!(activity.call_count(), 0);
}

#[tokio::test]
async fn activity_no_db500() {
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let error = customer_daily_activity::<ScriptStore, FakeActivity>(
        None,
        Some("proxy_admin"),
        customer_query(),
        &activity,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, CustomerActivityError::DatabaseNotConnected));
    assert_eq!(error.status_code(), 500);
    assert_eq!(
        error.detail_message(),
        Some(CommonProxyErrors::DbNotConnectedError.as_str().to_owned())
    );
    assert_eq!(activity.call_count(), 0);
}

#[tokio::test]
async fn activity_defaults_and_filter_passthrough() {
    let defaults = CustomerDailyActivityQuery::default();
    assert_eq!(defaults.end_user_ids, None);
    assert_eq!(defaults.exclude_end_user_ids, None);
    assert_eq!(defaults.start_date, None);
    assert_eq!(defaults.end_date, None);
    assert_eq!(defaults.model, None);
    assert_eq!(defaults.api_key, None);
    assert_eq!(defaults.page, 1);
    assert_eq!(defaults.page_size, 10);
    let store = ScriptStore::new();
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let query = CustomerDailyActivityQuery {
        end_user_ids: None,
        exclude_end_user_ids: None,
        start_date: Some("2025-01-02".to_owned()),
        end_date: Some("2025-01-03".to_owned()),
        model: Some("gpt-4o".to_owned()),
        api_key: Some("sk-test".to_owned()),
        page: 7,
        page_size: 3,
    };
    customer_daily_activity(Some(&store), Some("proxy_admin"), query, &activity)
        .await
        .unwrap();
    let filters = activity.request().filters;
    assert_eq!(filters.start_date.as_deref(), Some("2025-01-02"));
    assert_eq!(filters.end_date.as_deref(), Some("2025-01-03"));
    assert_eq!(filters.model.as_deref(), Some("gpt-4o"));
    assert_eq!(filters.api_key.as_deref(), Some("sk-test"));
    assert_eq!(filters.page, 7);
    assert_eq!(filters.page_size, 3);
}

#[tokio::test]
async fn comma_ids_preserve_spaces_empty_segments_duplicates() {
    let ids = split_team_filter(Some("eu-a, eu-b,,eu-a, eu-a")).unwrap();
    assert_eq!(ids, strings(&["eu-a", " eu-b", "", "eu-a", " eu-a"]));
    assert_eq!(split_team_filter(Some("")), None);
    assert_eq!(split_team_filter(None), None);
    let store = ScriptStore::new();
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let query = CustomerDailyActivityQuery {
        end_user_ids: Some("eu-a, eu-b,,eu-a, eu-a".to_owned()),
        exclude_end_user_ids: Some("ex-a, ex-b,,".to_owned()),
        ..customer_query()
    };
    customer_daily_activity(Some(&store), Some("proxy_admin"), query, &activity)
        .await
        .unwrap();
    let expected = strings(&["eu-a", " eu-b", "", "eu-a", " eu-a"]);
    assert_eq!(
        store.calls(),
        vec![StoreCall::Aliases(Some(expected.clone()))]
    );
    let request = activity.request();
    assert_eq!(request.entity_ids.as_deref(), Some(expected.as_slice()));
    assert_eq!(
        request.exclude_entity_ids.as_slice(),
        strings(&["ex-a", " ex-b", "", ""]).as_slice()
    );
}

#[tokio::test]
async fn alias_metadata_null_missing_rows() {
    let store = ScriptStore::new().with_aliases(vec![
        alias("u-1", Some("Alice")),
        alias("u-2", None),
        alias("u-other", Some("Outside")),
    ]);
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let mut query = customer_query();
    query.end_user_ids = Some("u-1,u-2,u-missing".to_owned());
    customer_daily_activity(Some(&store), Some("proxy_admin"), query, &activity)
        .await
        .unwrap();
    let request = activity.request();
    assert_eq!(
        request.entity_ids.as_deref(),
        Some(strings(&["u-1", "u-2", "u-missing"]).as_slice())
    );
    let expected: BTreeMap<String, Option<String>> = [
        ("u-1".to_owned(), Some("Alice".to_owned())),
        ("u-2".to_owned(), None),
    ]
    .into_iter()
    .collect();
    assert_eq!(request.entity_metadata, expected);
    assert!(!request.entity_metadata.contains_key("u-other"));
}

#[tokio::test]
async fn empty_scope_never_all() {
    let store = ScriptStore::new().with_aliases(vec![alias("u-1", Some("Alice"))]);
    let scope = customer_daily_activity_scope(&store, Some(&[]))
        .await
        .unwrap();
    assert_eq!(scope.end_user_ids, Some(Vec::new()));
    assert!(scope.end_user_metadata.is_empty());
    assert_eq!(store.calls(), vec![StoreCall::Aliases(Some(Vec::new()))]);
    let missing_store = ScriptStore::new();
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let mut query = customer_query();
    query.end_user_ids = Some("u-missing".to_owned());
    customer_daily_activity(Some(&missing_store), Some("proxy_admin"), query, &activity)
        .await
        .unwrap();
    let request = activity.request();
    assert_eq!(request.entity_ids, Some(strings(&["u-missing"])));
    assert!(request.entity_metadata.is_empty());
}

#[tokio::test]
async fn activity_table_entity_and_exclusions() {
    let store = ScriptStore::new().with_aliases(vec![alias("eu-a", Some("Alpha"))]);
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let query = CustomerDailyActivityQuery {
        end_user_ids: Some("eu-a".to_owned()),
        exclude_end_user_ids: Some("ex-a, ex-b,,".to_owned()),
        start_date: Some("2025-02-01".to_owned()),
        end_date: Some("2025-02-28".to_owned()),
        model: Some("gpt-4o-mini".to_owned()),
        api_key: Some("sk-live".to_owned()),
        page: 4,
        page_size: 25,
    };
    customer_daily_activity(Some(&store), Some("proxy_admin"), query, &activity)
        .await
        .unwrap();
    let request = activity.request();
    assert_eq!(request.table, DailyActivityTable::Customer);
    assert_eq!(request.entity_id_field, "end_user_id");
    assert_eq!(request.entity_ids, Some(strings(&["eu-a"])));
    assert_eq!(
        request.exclude_entity_ids.as_slice(),
        strings(&["ex-a", " ex-b", "", ""]).as_slice()
    );
    assert_eq!(
        request.entity_metadata.get("eu-a"),
        Some(&Some("Alpha".to_owned()))
    );
    assert_eq!(request.filters.page, 4);
    assert_eq!(request.filters.page_size, 25);
    assert_eq!(request.filters.model.as_deref(), Some("gpt-4o-mini"));
}

#[tokio::test]
async fn activity_errors_not_locally_wrapped() {
    let invalid = CustomerActivityError::from(DailyActivityFailure::InvalidDate {
        reason: "Invalid date range: end_date must be on or after start_date".to_owned(),
    });
    assert_eq!(invalid.status_code(), 400);
    assert_eq!(
        invalid.detail_message(),
        Some("Invalid date range: end_date must be on or after start_date".to_owned())
    );
    let failed = CustomerActivityError::from(DailyActivityFailure::Failed {
        message: "boom".to_owned(),
    });
    assert_eq!(failed.status_code(), 500);
    assert_eq!(failed.detail_message(), None);
    let store = CustomerActivityError::from(StoreError::Read(DbError::NoDbConnected));
    assert_eq!(store.status_code(), 500);
    assert_eq!(store.detail_message(), None);
    let script = ScriptStore::new();
    let activity = FakeActivity::new(ActivityOutcome::Failed);
    let error = customer_daily_activity(
        Some(&script),
        Some("proxy_admin"),
        customer_query(),
        &activity,
    )
    .await
    .unwrap_err();
    let CustomerActivityError::Activity(DailyActivityFailure::Failed { message }) = error else {
        panic!("the activity failure stays unwrapped");
    };
    assert_eq!(message, "the daily activity read failed");
}

#[tokio::test]
async fn no_database_writes() {
    let source = include_str!("store.rs");
    assert!(!source.contains("INSERT"), "store.rs contains INSERT");
    assert!(!source.contains("DELETE"), "store.rs contains DELETE");
    assert!(!source.contains("UPDATE"), "store.rs contains UPDATE");
    let store = ScriptStore::new()
        .with_customer(customer("u-1"))
        .with_aliases(vec![alias("u-1", Some("Alice"))]);
    end_user_info(Some(&store), "u-1").await.unwrap();
    list_end_users(Some(&store), Some("proxy_admin"))
        .await
        .unwrap();
    let activity = FakeActivity::new(ActivityOutcome::Page);
    customer_daily_activity(
        Some(&store),
        Some("proxy_admin"),
        customer_query(),
        &activity,
    )
    .await
    .unwrap();
    assert_eq!(
        store.calls(),
        vec![
            StoreCall::Find("u-1".to_owned()),
            StoreCall::List,
            StoreCall::Aliases(None),
        ]
    );
}
