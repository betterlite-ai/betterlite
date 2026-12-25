#![cfg(test)]

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::Role;
use chrono::NaiveDate;
use chrono::NaiveDateTime;
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::list_api::plan::types::Predicate;
use crate::list_api::plan::types::QueryPlan;
use crate::management_envelopes::ListResponse;
use crate::management_envelopes::ProblemDetail;

use super::BudgetListState;
use super::item::BudgetListItem;
use super::router;
use super::spec::budgets_list_spec;
use super::store::BudgetListError;
use super::store::BudgetListStore;

mod postgres;

const BUDGETS_URI: &str = "/management/v1/budgets";

#[derive(Default)]
struct FakeStore {
    rows: Vec<BudgetListItem>,
    total: Option<u64>,
    fail: bool,
    calls: Mutex<Vec<&'static str>>,
    counted: Mutex<Option<Vec<Predicate>>>,
    paged: Mutex<Option<QueryPlan>>,
}

impl FakeStore {
    fn with_rows(rows: Vec<BudgetListItem>) -> Self {
        Self {
            rows,
            total: None,
            fail: false,
            calls: Mutex::new(Vec::new()),
            counted: Mutex::new(None),
            paged: Mutex::new(None),
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().expect("calls lock").clone()
    }

    fn counted(&self) -> Vec<Predicate> {
        self.counted
            .lock()
            .expect("counted lock")
            .clone()
            .expect("a count ran")
    }

    fn paged(&self) -> QueryPlan {
        self.paged
            .lock()
            .expect("paged lock")
            .clone()
            .expect("a page query ran")
    }
}

#[async_trait]
impl BudgetListStore for FakeStore {
    async fn count(&self, where_: &[Predicate]) -> Result<u64, BudgetListError> {
        self.calls.lock().expect("calls lock").push("count");
        *self.counted.lock().expect("counted lock") = Some(where_.to_vec());
        if self.fail {
            return Err(BudgetListError::Unrepresentable);
        }
        Ok(self
            .total
            .unwrap_or_else(|| u64::try_from(self.rows.len()).unwrap_or(0)))
    }

    async fn find_many(&self, plan: &QueryPlan) -> Result<Vec<BudgetListItem>, BudgetListError> {
        self.calls.lock().expect("calls lock").push("find_many");
        *self.paged.lock().expect("paged lock") = Some(plan.clone());
        if self.fail {
            return Err(BudgetListError::Unrepresentable);
        }
        Ok(self.rows.clone())
    }
}

fn caller(roles: &[Role]) -> AuthContext {
    let roles_json = serde_json::to_string(roles).expect("roles json");
    let raw = format!(
        r#"{{"principal_type":"human","subject":"caller","roles":{roles_json},"auth_method":"api_key"}}"#
    );
    let principal: Principal = serde_json::from_str(&raw).expect("test principal");
    AuthContext { principal }
}

fn admin() -> AuthContext {
    caller(&[Role::PlatformAdmin])
}

fn viewer() -> AuthContext {
    caller(&[Role::PlatformViewer])
}

fn internal_user() -> AuthContext {
    caller(&[])
}

fn app(fake: Option<Arc<FakeStore>>) -> Router {
    let store: Option<Arc<dyn BudgetListStore>> =
        fake.map(|owned| -> Arc<dyn BudgetListStore> { owned });
    router(BudgetListState { store })
}

struct Reply {
    status: StatusCode,
    content_type: Option<String>,
    body: Vec<u8>,
}

impl Reply {
    fn json<T>(&self) -> T
    where
        T: for<'de> Deserialize<'de>,
    {
        serde_json::from_slice(&self.body).expect("json body")
    }
}

async fn get(app: Router, uri: &str, caller: Option<&AuthContext>) -> Reply {
    let mut request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    let response = app.oneshot(request).await.expect("router response");
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .map(|value| value.to_str().expect("content type text").to_owned());
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    Reply {
        status,
        content_type,
        body: body.to_vec(),
    }
}

fn timestamp(year: i32, month: u32, day: u32, micros: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|date| date.and_hms_micro_opt(3, 4, 5, micros))
        .expect("a representable timestamp")
}

fn item(budget_id: &str) -> BudgetListItem {
    BudgetListItem {
        budget_id: budget_id.to_owned(),
        max_budget: None,
        soft_budget: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        budget_duration: None,
        budget_reset_at: None,
        created_at: timestamp(2026, 1, 2, 0),
        updated_at: timestamp(2026, 1, 2, 0),
    }
}

fn problem_body(reply: &Reply) -> ProblemDetail {
    reply.json()
}

#[tokio::test]
async fn budgets_spec_matches_the_declared_collection() {
    let spec = budgets_list_spec().validate().expect("a valid spec");
    assert_eq!(spec.resource, "budgets");
    assert_eq!(spec.default_page_size, 50);
    assert_eq!(spec.max_page_size, 100);
    assert_eq!(spec.tiebreaker, "budget_id");
    assert_eq!(spec.default_sort.len(), 1);
    assert_eq!(spec.default_sort[0].field, "created_at");
    assert!(spec.default_sort[0].descending);
    assert!(!spec.sortable.contains("budget_duration"));
    assert_eq!(spec.sortable.len(), 6);
    assert_eq!(spec.filters.len(), 3);
}

#[tokio::test]
async fn admin_receives_the_scoped_page_with_links_and_numeric_limits() {
    let mut row = item("budget-a");
    row.soft_budget = Some("12.5".parse::<Decimal>().expect("money"));
    row.tpm_limit = Some(60_000);
    row.tpd_limit = Some(90_000);
    row.budget_duration = Some("7d".to_owned());
    let store = Arc::new(FakeStore {
        rows: vec![row],
        total: Some(120),
        fail: false,
        calls: Mutex::new(Vec::new()),
        counted: Mutex::new(None),
        paged: Mutex::new(None),
    });
    let reply = get(app(Some(Arc::clone(&store))), BUDGETS_URI, Some(&admin())).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.content_type.as_deref(), Some("application/json"));
    let listed: ListResponse<BudgetListItem> = reply.json();
    assert_eq!(listed.meta.total_count, 120);
    assert_eq!(listed.meta.page, 1);
    assert_eq!(listed.meta.page_size, 50);
    assert_eq!(listed.meta.total_pages, 3);
    assert_eq!(listed.links.self_link, "/management/v1/budgets?page=1");
    assert_eq!(listed.links.first, "/management/v1/budgets?page=1");
    assert_eq!(listed.links.prev, None);
    assert_eq!(
        listed.links.next.as_deref(),
        Some("/management/v1/budgets?page=2")
    );
    assert_eq!(listed.links.last, "/management/v1/budgets?page=3");
    assert_eq!(listed.data.len(), 1);
    assert_eq!(listed.data[0].tpm_limit, Some(60_000));
    let plan = store.paged();
    assert_eq!(plan.skip, 0);
    assert_eq!(plan.take, 50);
    assert_eq!(plan.order.len(), 2);
    assert_eq!(plan.order[0].field, "created_at");
    assert!(plan.order[0].descending);
    assert_eq!(plan.order[1].field, "budget_id");
    assert!(!plan.order[1].descending);
    assert!(store.counted().is_empty());
}

#[tokio::test]
async fn admin_viewer_receives_the_collection() {
    let store = Arc::new(FakeStore::default());
    let reply = get(app(Some(store)), BUDGETS_URI, Some(&viewer())).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.content_type.as_deref(), Some("application/json"));
}

#[tokio::test]
async fn internal_user_is_forbidden_before_any_query() {
    let store = Arc::new(FakeStore::default());
    let reply = get(
        app(Some(Arc::clone(&store))),
        &format!("{BUDGETS_URI}?nope=1"),
        Some(&internal_user()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.content_type.as_deref(),
        Some("application/problem+json")
    );
    let problem = problem_body(&reply);
    assert_eq!(problem.r#type, "urn:litellm:error:forbidden");
    assert_eq!(problem.status, 403);
    assert!(store.calls().is_empty());
}

#[tokio::test]
async fn missing_database_outranks_a_forbidden_caller() {
    let reply = get(app(None), BUDGETS_URI, Some(&internal_user())).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        reply.content_type.as_deref(),
        Some("application/problem+json")
    );
    let problem = problem_body(&reply);
    assert_eq!(problem.r#type, "urn:litellm:error:database-not-connected");
    assert_eq!(problem.status, 503);
}

#[tokio::test]
async fn missing_database_outranks_query_validation() {
    let reply = get(
        app(None),
        &format!("{BUDGETS_URI}?page=0&nope=1"),
        Some(&admin()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        problem_body(&reply).r#type,
        "urn:litellm:error:database-not-connected"
    );
}

#[tokio::test]
async fn missing_caller_is_unauthenticated() {
    let reply = get(app(Some(Arc::new(FakeStore::default()))), BUDGETS_URI, None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.content_type.as_deref(), Some("application/json"));
}

#[tokio::test]
async fn query_failure_maps_to_internal_server_error() {
    let store = Arc::new(FakeStore {
        rows: Vec::new(),
        total: None,
        fail: true,
        calls: Mutex::new(Vec::new()),
        counted: Mutex::new(None),
        paged: Mutex::new(None),
    });
    let reply = get(app(Some(Arc::clone(&store))), BUDGETS_URI, Some(&admin())).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.content_type.as_deref(),
        Some("application/problem+json")
    );
    let problem = problem_body(&reply);
    assert_eq!(problem.r#type, "urn:litellm:error:internal-server-error");
    assert_eq!(problem.status, 500);
    assert_eq!(problem.detail, "Failed to list budgets.");
    assert_eq!(store.calls(), vec!["count"]);
}

#[tokio::test]
async fn filters_search_and_pagination_reach_the_store() {
    let store = Arc::new(FakeStore::default());
    let uri = format!(
        "{BUDGETS_URI}?page=2&page_size=2&sort=-max_budget&q=team&filter%5Bbudget_duration%5D%5Bin%5D=7d,30d&filter%5Bmax_budget%5D%5Bgte%5D=2.5"
    );
    let reply = get(app(Some(Arc::clone(&store))), &uri, Some(&admin())).await;
    assert_eq!(reply.status, StatusCode::OK);
    let plan = store.paged();
    assert_eq!(plan.skip, 2);
    assert_eq!(plan.take, 2);
    assert_eq!(plan.order[0].field, "max_budget");
    assert!(plan.order[0].descending);
    assert_eq!(plan.order[1].field, "budget_id");
    assert_eq!(store.counted(), plan.where_);
    assert!(plan.where_.len() >= 3);
    let listed: ListResponse<BudgetListItem> = reply.json();
    assert_eq!(listed.meta.page, 2);
    assert_eq!(listed.meta.page_size, 2);
    assert_eq!(
        listed.links.prev.as_deref(),
        Some(
            "/management/v1/budgets?page_size=2&sort=-max_budget&q=team&filter%5Bbudget_duration%5D%5Bin%5D=7d%2C30d&filter%5Bmax_budget%5D%5Bgte%5D=2.5&page=1"
        )
    );
}

#[tokio::test]
async fn empty_collection_reports_zero_pages_and_a_first_last_link() {
    let store = Arc::new(FakeStore::default());
    let reply = get(
        app(Some(Arc::clone(&store))),
        &format!("{BUDGETS_URI}?page=3"),
        Some(&admin()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let listed: ListResponse<BudgetListItem> = reply.json();
    assert_eq!(listed.meta.total_count, 0);
    assert_eq!(listed.meta.page, 3);
    assert_eq!(listed.meta.total_pages, 0);
    assert!(listed.data.is_empty());
    assert_eq!(listed.links.last, "/management/v1/budgets?page=1");
    assert_eq!(
        listed.links.next, None,
        "a page beyond the end has no next link"
    );
    assert_eq!(
        listed.links.prev.as_deref(),
        Some("/management/v1/budgets?page=2")
    );
}

#[tokio::test]
async fn page_query_is_capped_and_defaulted_by_the_spec() {
    let store = Arc::new(FakeStore::default());
    let capped = get(
        app(Some(Arc::clone(&store))),
        &format!("{BUDGETS_URI}?page_size=250"),
        Some(&admin()),
    )
    .await;
    assert_eq!(capped.status, StatusCode::OK);
    assert_eq!(store.paged().take, 100);
    let defaulted = get(app(Some(Arc::clone(&store))), BUDGETS_URI, Some(&admin())).await;
    assert_eq!(defaulted.status, StatusCode::OK);
    assert_eq!(store.paged().take, 50);
}

#[tokio::test]
async fn unknown_query_parameter_lists_every_allowed_name() {
    let reply = get(
        app(Some(Arc::new(FakeStore::default()))),
        &format!("{BUDGETS_URI}?nope=1"),
        Some(&admin()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.content_type.as_deref(),
        Some("application/problem+json")
    );
    let problem = problem_body(&reply);
    assert_eq!(problem.r#type, "urn:litellm:error:unknown-query-parameter");
    assert_eq!(
        problem.allowed.expect("an allowed list"),
        vec![
            "filter[budget_duration][in]",
            "filter[budget_duration][is_null]",
            "filter[created_at][gte]",
            "filter[created_at][lte]",
            "filter[max_budget][gte]",
            "filter[max_budget][is_null]",
            "filter[max_budget][lte]",
            "page",
            "page_size",
            "q",
            "sort",
        ]
    );
}

#[tokio::test]
async fn duplicate_query_parameter_is_rejected() {
    let reply = get(
        app(Some(Arc::new(FakeStore::default()))),
        &format!("{BUDGETS_URI}?page=1&page=2"),
        Some(&admin()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let problem = problem_body(&reply);
    assert_eq!(
        problem.r#type,
        "urn:litellm:error:duplicate-query-parameter"
    );
    assert_eq!(
        problem.detail,
        "Repeated query parameter(s): page. Each may appear once; use a comma-separated list for multiple sort keys or filter values."
    );
}

#[tokio::test]
async fn duration_sort_is_rejected_with_the_sortable_fields() {
    let reply = get(
        app(Some(Arc::new(FakeStore::default()))),
        &format!("{BUDGETS_URI}?sort=budget_duration"),
        Some(&admin()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let problem = problem_body(&reply);
    assert_eq!(problem.r#type, "urn:litellm:error:invalid-sort-field");
    assert_eq!(
        problem.allowed.expect("an allowed list"),
        vec![
            "budget_id",
            "created_at",
            "max_budget",
            "rpm_limit",
            "tpd_limit",
            "tpm_limit",
        ]
    );
}

#[rstest]
#[case::created_at("created_at", vec!["gte", "lte"])]
#[case::max_budget("max_budget", vec!["gte", "is_null", "lte"])]
#[case::budget_duration("budget_duration", vec!["in", "is_null"])]
#[tokio::test]
async fn bare_equality_is_rejected_on_every_declared_filter(
    #[case] field: &str,
    #[case] allowed: Vec<&str>,
) {
    let reply = get(
        app(Some(Arc::new(FakeStore::default()))),
        &format!("{BUDGETS_URI}?filter%5B{field}%5D=1"),
        Some(&admin()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let problem = problem_body(&reply);
    assert_eq!(
        problem.r#type,
        "urn:litellm:error:unsupported-filter-operator"
    );
    assert_eq!(problem.allowed.expect("an allowed list"), allowed);
}

#[tokio::test]
async fn null_money_and_bigint_limits_are_json_numbers() {
    let mut row = item("budget-a");
    row.soft_budget = Some("12.5".parse::<Decimal>().expect("money"));
    row.tpm_limit = Some(60_000);
    row.rpm_limit = Some(6_000_000_000);
    row.tpd_limit = Some(90_000);
    let reply = get(
        app(Some(Arc::new(FakeStore::with_rows(vec![row])))),
        BUDGETS_URI,
        Some(&admin()),
    )
    .await;
    let body = String::from_utf8(reply.body).expect("utf-8 body");
    assert!(body.contains(r#""max_budget":null"#), "{body}");
    assert!(body.contains(r#""soft_budget":12.5"#), "{body}");
    assert!(body.contains(r#""tpm_limit":60000"#), "{body}");
    assert!(body.contains(r#""rpm_limit":6000000000"#), "{body}");
    assert!(body.contains(r#""tpd_limit":90000"#), "{body}");
    assert!(body.contains(r#""budget_reset_at":null"#), "{body}");
}

#[test]
fn item_serde_round_trips_python_isoformat() {
    let raw = r#"{
        "budget_id": "team-a",
        "max_budget": 12.5,
        "soft_budget": null,
        "tpm_limit": 60000,
        "rpm_limit": null,
        "tpd_limit": null,
        "budget_duration": "7d",
        "budget_reset_at": "2026-02-01T00:00:00",
        "created_at": "2026-01-02T03:04:05.120000",
        "updated_at": "2026-01-02T03:04:05"
    }"#;
    let parsed: BudgetListItem = serde_json::from_str(raw).expect("a budget item");
    assert_eq!(
        parsed.max_budget,
        Some("12.5".parse::<Decimal>().expect("money"))
    );
    assert_eq!(parsed.created_at, timestamp(2026, 1, 2, 120_000));
    assert_eq!(parsed.updated_at, timestamp(2026, 1, 2, 0));
    assert_eq!(
        parsed.budget_reset_at,
        NaiveDate::from_ymd_opt(2026, 2, 1).and_then(|date| date.and_hms_opt(0, 0, 0))
    );
    let text = serde_json::to_string(&parsed).expect("serialized item");
    assert!(
        text.contains(r#""budget_reset_at":"2026-02-01T00:00:00""#),
        "{text}"
    );
    assert!(
        text.contains(r#""created_at":"2026-01-02T03:04:05.120000""#),
        "{text}"
    );
    assert!(
        text.contains(r#""updated_at":"2026-01-02T03:04:05""#),
        "{text}"
    );
}

#[test]
fn item_serde_defaults_a_missing_reset_and_rejects_bad_timestamps() {
    let without_reset = r#"{
        "budget_id": "team-b",
        "budget_reset_at": null,
        "created_at": "2026-01-02T03:04:05",
        "updated_at": "2026-01-02T03:04:05"
    }"#;
    let null_reset: BudgetListItem = serde_json::from_str(without_reset).expect("a null reset");
    assert_eq!(null_reset.budget_reset_at, None);
    let refused = serde_json::from_str::<BudgetListItem>(
        r#"{"budget_id":"x","created_at":"nope","updated_at":"2026-01-02T03:04:05"}"#,
    )
    .expect_err("a bad timestamp is rejected");
    assert!(refused.is_data(), "{refused}");
}

#[tokio::test]
async fn timestamps_serialize_like_python_isoformat() {
    let mut row = item("budget-a");
    row.created_at = timestamp(2026, 1, 2, 120_000);
    row.updated_at = timestamp(2026, 1, 2, 0);
    let reply = get(
        app(Some(Arc::new(FakeStore::with_rows(vec![row])))),
        BUDGETS_URI,
        Some(&admin()),
    )
    .await;
    let body = String::from_utf8(reply.body).expect("utf-8 body");
    assert!(
        body.contains(r#""created_at":"2026-01-02T03:04:05.120000""#),
        "{body}"
    );
    assert!(
        body.contains(r#""updated_at":"2026-01-02T03:04:05""#),
        "{body}"
    );
}
