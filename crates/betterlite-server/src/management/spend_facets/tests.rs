#![cfg(test)]

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_management::list_api::problem::PROBLEM_CONTENT_TYPE;
use betterlite_server_management::management_envelopes::{FacetListResponse, ProblemDetail};
use chrono::{DateTime, Utc};
use rstest::rstest;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::auth::route_match::admit;
use crate::routes::tests::{empty_config, state_for};
use crate::team_access::caller::TeamCaller;

use super::query::{self, Column, Window};
use super::scope::{TeamScope, Visibility};
use super::store::{self, FacetParam, FacetQuery, FacetStore};
use super::{END_USERS_PATH, SpendFacetState, USERS_PATH, router};

mod database;

const BOUNDS: &str =
    "filter[startTime][gte]=2026-07-23T00:00:00Z&filter[startTime][lte]=2026-07-24T00:00:00Z";
const BOUNDS_URI: &str = "filter%5BstartTime%5D%5Bgte%5D=2026-07-23T00%3A00%3A00Z&filter%5BstartTime%5D%5Blte%5D=2026-07-24T00%3A00%3A00Z";

struct RecordingStore {
    values: Vec<String>,
    fails: bool,
    seen: Mutex<Vec<FacetQuery>>,
}

#[async_trait]
impl FacetStore for RecordingStore {
    async fn facet_values(&self, query: &FacetQuery) -> Result<Vec<String>, DbError> {
        self.seen
            .lock()
            .expect("the store lock")
            .push(query.clone());
        if self.fails {
            return Err(DbError::NoDbConnected);
        }
        Ok(self.values.clone())
    }
}

struct RecordingScope {
    teams: Vec<String>,
    seen: Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl TeamScope for RecordingScope {
    async fn visible_team_ids(&self, caller: &TeamCaller) -> Vec<String> {
        self.seen
            .lock()
            .expect("the scope lock")
            .push(caller.user_id.clone());
        self.teams.clone()
    }
}

fn recording_store(values: Vec<String>) -> Arc<RecordingStore> {
    Arc::new(RecordingStore {
        values,
        fails: false,
        seen: Mutex::new(Vec::new()),
    })
}

fn failing_store() -> Arc<RecordingStore> {
    Arc::new(RecordingStore {
        values: Vec::new(),
        fails: true,
        seen: Mutex::new(Vec::new()),
    })
}

fn recording_scope(teams: &[&str]) -> Arc<RecordingScope> {
    Arc::new(RecordingScope {
        teams: teams.iter().map(|team| (*team).to_owned()).collect(),
        seen: Mutex::new(Vec::new()),
    })
}

fn state(
    store: Option<Arc<RecordingStore>>,
    scope: Option<Arc<RecordingScope>>,
) -> SpendFacetState {
    let facet_store = store.map(|value| -> Arc<dyn FacetStore> { value });
    let team_scope = scope.map(|value| -> Arc<dyn TeamScope> { value });
    SpendFacetState {
        store: facet_store,
        scope: team_scope,
    }
}

fn caller(user_id: Option<&str>, role: Option<&str>) -> AuthContext {
    let user = user_id
        .map(|id| format!(",\"user\":{{\"id\":\"{id}\"}}"))
        .unwrap_or_default();
    let roles = role.map_or_else(|| "[]".to_owned(), |stored| format!("[\"{stored}\"]"));
    let raw = format!(
        "{{\"principal_type\":\"human\",\"subject\":\"subject\",\"roles\":{roles},\"auth_method\":\"api_key\"{user}}}"
    );
    let principal: Principal = serde_json::from_str(&raw).expect("the test principal parses");
    AuthContext { principal }
}

fn internal_user(user_id: Option<&str>) -> AuthContext {
    caller(user_id, None)
}

fn admin() -> AuthContext {
    caller(Some("admin"), Some("platform_admin"))
}

fn timestamp(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("the test timestamp parses")
        .with_timezone(&Utc)
}

fn window() -> Window {
    Window {
        start: timestamp("2026-07-23T00:00:00Z"),
        end: timestamp("2026-07-24T00:00:00Z"),
    }
}

fn values(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("user-{index:02}")).collect()
}

async fn call(
    state: SpendFacetState,
    uri: &str,
    identity: Option<AuthContext>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("the request builds");
    if let Some(context) = identity {
        request.extensions_mut().insert(context);
    }
    let response = router(state)
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the response reads")
        .to_vec();
    (status, headers, body)
}

fn list_body(body: &[u8]) -> FacetListResponse {
    serde_json::from_slice(body).expect("the response is a facet list")
}

fn problem_body(body: &[u8]) -> ProblemDetail {
    serde_json::from_slice(body).expect("the response is a problem document")
}

fn users_uri(extra: &str) -> String {
    format!("{USERS_PATH}?{BOUNDS_URI}{extra}")
}

fn content_type(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(CONTENT_TYPE)?;
    value.to_str().ok()
}

fn page_occurrences(link: &str) -> usize {
    link.matches("page=").count()
}

#[test]
fn defaults_apply_when_q_page_and_page_size_are_absent() {
    let decoded = query::decode_spend_facet_query_bytes(BOUNDS.as_bytes())
        .expect("the bounds are valid")
        .query;
    assert_eq!(decoded.window, window());
    assert_eq!(decoded.pattern, None);
    assert_eq!(decoded.page, 1);
    assert_eq!(decoded.page_size, 50);
}

#[test]
fn repeated_parameters_keep_the_last_value() {
    let raw = "filter[startTime][gte]=not-a-date&filter[startTime][gte]=2026-07-23T00:00:00Z&filter[startTime][lte]=2026-07-24T00:00:00Z&q=first&q=second&page=9&page=2&page_size=7";
    let decoded = query::decode_spend_facet_query_bytes(raw.as_bytes())
        .expect("the last values are valid")
        .query;
    assert_eq!(decoded.window, window());
    assert_eq!(decoded.pattern.as_deref(), Some("second"));
    assert_eq!(decoded.page, 2);
    assert_eq!(decoded.page_size, 7);
}

#[test]
fn naive_timestamps_are_read_as_utc_and_offsets_are_converted() {
    let naive = query::decode_spend_facet_query_bytes(
        b"filter[startTime][gte]=2026-07-23T00:00:00&filter[startTime][lte]=2026-07-24T00:00:00",
    )
    .expect("naive timestamps parse")
    .query;
    assert_eq!(naive.window, window());
    let offset = query::decode_spend_facet_query_bytes(
        b"filter[startTime][gte]=2026-07-23T02%3A00%3A00%2B02%3A00&filter[startTime][lte]=2026-07-24T02%3A00%3A00%2B02%3A00",
    )
    .expect("offset timestamps parse")
    .query;
    assert_eq!(offset.window, window());
    let minute = query::decode_spend_facet_query_bytes(
        b"filter[startTime][gte]=2026-07-23T00:00&filter[startTime][lte]=2026-07-24T00:00",
    )
    .expect("minute precision parses like pydantic")
    .query;
    assert_eq!(minute.window, window());
    let fraction = query::decode_spend_facet_query_bytes(
        b"filter[startTime][gte]=2026-07-23T00:00:00.123456789&filter[startTime][lte]=2026-07-24T00:00:00.999999999",
    )
    .expect("pydantic truncates a fraction past a microsecond")
    .query;
    assert_eq!(
        fraction.window.start,
        DateTime::parse_from_rfc3339("2026-07-23T00:00:00.123456Z")
            .expect("the truncated timestamp parses")
            .with_timezone(&Utc)
    );
}

#[rstest]
#[case::missing_both(
    "",
    "filter[startTime][gte]: Field required; filter[startTime][lte]: Field required"
)]
#[case::page_zero(
    "filter[startTime][gte]=2026-07-23T00:00:00Z&filter[startTime][lte]=2026-07-24T00:00:00Z&page=0",
    "page: Input should be greater than or equal to 1"
)]
#[case::page_not_an_integer(
    "filter[startTime][gte]=2026-07-23T00:00:00Z&filter[startTime][lte]=2026-07-24T00:00:00Z&page=abc",
    "page: Input should be a valid integer, unable to parse string as an integer"
)]
#[case::page_lone_sign(
    "filter[startTime][gte]=2026-07-23T00:00:00Z&filter[startTime][lte]=2026-07-24T00:00:00Z&page=-",
    "page: Input should be a valid integer, unable to parse string as an integer"
)]
#[case::page_size_above_the_cap(
    "filter[startTime][gte]=2026-07-23T00:00:00Z&filter[startTime][lte]=2026-07-24T00:00:00Z&page_size=101",
    "page_size: Input should be less than or equal to 100"
)]
#[case::page_size_zero(
    "filter[startTime][gte]=2026-07-23T00:00:00Z&filter[startTime][lte]=2026-07-24T00:00:00Z&page_size=0",
    "page_size: Input should be greater than or equal to 1"
)]
#[case::bad_datetime(
    "filter[startTime][gte]=nope&filter[startTime][lte]=2026-07-24T00:00:00Z",
    "filter[startTime][gte]: Input should be a valid datetime"
)]
fn invalid_queries_report_the_pydantic_detail(#[case] raw: &str, #[case] detail: &str) {
    let error =
        query::decode_spend_facet_query_bytes(raw.as_bytes()).expect_err("the query is invalid");
    assert_eq!(error.0.status, 400);
    assert_eq!(error.0.r#type, "urn:litellm:error:invalid-query-parameter");
    assert_eq!(error.0.title, "Invalid query parameter");
    assert_eq!(error.0.detail, detail);
}

#[test]
fn unknown_parameters_win_over_missing_bounds() {
    let error = query::decode_spend_facet_query_bytes(b"bogus=1")
        .expect_err("the query has an unknown parameter");
    assert_eq!(error.0.detail, "Unrecognized query parameter(s): bogus.");
    let allowed = error.0.allowed.expect("the allowed names");
    assert_eq!(
        allowed,
        vec![
            "filter[startTime][gte]".to_owned(),
            "filter[startTime][lte]".to_owned(),
            "page".to_owned(),
            "page_size".to_owned(),
            "q".to_owned(),
        ]
    );
}

#[rstest]
#[case::smallest(1_u64, 1_u64)]
#[case::largest(1, 100)]
fn page_and_page_size_boundaries_are_accepted(#[case] page: u64, #[case] page_size: u64) {
    let raw = format!("{BOUNDS}&page={page}&page_size={page_size}");
    let decoded = query::decode_spend_facet_query_bytes(raw.as_bytes())
        .expect("the boundaries are accepted")
        .query;
    assert_eq!(decoded.page, page);
    assert_eq!(decoded.page_size, page_size);
}

#[test]
fn an_empty_q_is_no_pattern() {
    let decoded = query::decode_spend_facet_query_bytes(format!("{BOUNDS}&q=").as_bytes())
        .expect("the query is valid")
        .query;
    assert_eq!(decoded.pattern, None);
}

#[test]
fn sql_keeps_distinct_and_the_ascending_sort_outside_the_bounded_scan() {
    let facet = FacetQuery {
        column: Column::User,
        window: window(),
        pattern: None,
        visibility: Visibility::Unrestricted,
        page: 1,
        page_size: 50,
    };
    let built = store::build_query(&facet);
    assert_eq!(
        built.sql,
        "SELECT DISTINCT \"user\" FROM (SELECT \"user\" FROM \"LiteLLM_SpendLogs\" WHERE \"startTime\" >= ($1::timestamptz AT TIME ZONE 'UTC') AND \"startTime\" <= ($2::timestamptz AT TIME ZONE 'UTC') AND \"user\" IS NOT NULL AND \"user\" != '' ORDER BY \"startTime\" DESC, request_id DESC LIMIT $3) recent ORDER BY \"user\" ASC LIMIT $4 OFFSET $5"
    );
    assert_eq!(
        built.params,
        vec![
            FacetParam::Timestamp(window().start),
            FacetParam::Timestamp(window().end),
            FacetParam::Integer(10_000),
            FacetParam::Integer(51),
            FacetParam::Integer(0),
        ]
    );
}

#[test]
fn sql_escapes_the_literal_wildcards_and_numbers_every_parameter() {
    let facet = FacetQuery {
        column: Column::EndUser,
        window: window(),
        pattern: Some("a%b_c\\d".to_owned()),
        visibility: Visibility::Restricted {
            user_id: Some("u1".to_owned()),
            team_ids: vec!["t1".to_owned(), "t2".to_owned()],
        },
        page: 3,
        page_size: 50,
    };
    let built = store::build_query(&facet);
    assert_eq!(
        built.sql,
        "SELECT DISTINCT end_user FROM (SELECT end_user FROM \"LiteLLM_SpendLogs\" WHERE \"startTime\" >= ($1::timestamptz AT TIME ZONE 'UTC') AND \"startTime\" <= ($2::timestamptz AT TIME ZONE 'UTC') AND end_user IS NOT NULL AND end_user != '' AND end_user ILIKE $3 ESCAPE '\\' AND (\"user\" = $4 OR team_id = ANY($5::text[])) ORDER BY \"startTime\" DESC, request_id DESC LIMIT $6) recent ORDER BY end_user ASC LIMIT $7 OFFSET $8"
    );
    assert_eq!(
        built.params,
        vec![
            FacetParam::Timestamp(window().start),
            FacetParam::Timestamp(window().end),
            FacetParam::Text("%a\\%b\\_c\\\\d%".to_owned()),
            FacetParam::Text("u1".to_owned()),
            FacetParam::Texts(vec!["t1".to_owned(), "t2".to_owned()]),
            FacetParam::Integer(10_000),
            FacetParam::Integer(51),
            FacetParam::Integer(100),
        ]
    );
}

#[test]
fn sql_uses_one_array_bind_for_teams_alone() {
    let facet = FacetQuery {
        column: Column::User,
        window: window(),
        pattern: None,
        visibility: Visibility::Restricted {
            user_id: None,
            team_ids: vec!["team-a".to_owned()],
        },
        page: 2,
        page_size: 10,
    };
    let built = store::build_query(&facet);
    assert!(
        built
            .sql
            .contains("AND (team_id = ANY($3::text[])) ORDER BY")
    );
    assert!(built.sql.ends_with("LIMIT $5 OFFSET $6"));
    assert_eq!(
        built.params[2],
        FacetParam::Texts(vec!["team-a".to_owned()])
    );
}

#[test]
fn sql_without_identity_or_teams_is_the_false_predicate() {
    let facet = FacetQuery {
        column: Column::User,
        window: window(),
        pattern: None,
        visibility: Visibility::Restricted {
            user_id: None,
            team_ids: Vec::new(),
        },
        page: 1,
        page_size: 50,
    };
    let built = store::build_query(&facet);
    assert!(built.sql.contains("AND FALSE ORDER BY"));
    assert_eq!(built.params.len(), 5);
}

#[test]
fn sql_binds_an_empty_user_id_instead_of_dropping_it() {
    let facet = FacetQuery {
        column: Column::EndUser,
        window: window(),
        pattern: None,
        visibility: Visibility::Restricted {
            user_id: Some(String::new()),
            team_ids: Vec::new(),
        },
        page: 1,
        page_size: 50,
    };
    let built = store::build_query(&facet);
    assert!(built.sql.contains("AND (\"user\" = $3) ORDER BY"));
    assert_eq!(built.params[2], FacetParam::Text(String::new()));
}

#[test]
fn sql_treats_an_empty_pattern_as_no_search() {
    let facet = FacetQuery {
        column: Column::User,
        window: window(),
        pattern: Some(String::new()),
        visibility: Visibility::Unrestricted,
        page: 1,
        page_size: 50,
    };
    let built = store::build_query(&facet);
    assert!(!built.sql.contains("ILIKE"));
    assert_eq!(built.params.len(), 5);
}

#[test]
fn sql_search_without_a_scope_still_advances_the_scan_index() {
    let facet = FacetQuery {
        column: Column::User,
        window: window(),
        pattern: Some("acme".to_owned()),
        visibility: Visibility::Unrestricted,
        page: 1,
        page_size: 50,
    };
    let built = store::build_query(&facet);
    assert!(
        built
            .sql
            .contains("AND \"user\" ILIKE $3 ESCAPE '\\' ORDER BY")
    );
    assert!(built.sql.ends_with("LIMIT $5 OFFSET $6"));
    assert_eq!(built.params[2], FacetParam::Text("%acme%".to_owned()));
}

#[tokio::test]
async fn handler_lists_the_first_page_and_reports_has_more() {
    let store = recording_store(values(51));
    let identity = admin();
    let (status, headers, body) = call(
        state(Some(Arc::clone(&store)), None),
        &users_uri(""),
        Some(identity),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), Some("application/json"));
    let response = list_body(&body);
    assert_eq!(response.data.len(), 50);
    assert_eq!(response.data[0], "user-00");
    assert_eq!(response.meta.page, 1);
    assert_eq!(response.meta.page_size, 50);
    assert!(response.meta.has_more);
    assert_eq!(response.links.prev, None);
    let next = response.links.next.expect("the lookahead adds a next link");
    assert!(next.contains("page=2"));
    assert!(response.links.self_link.contains("page=1"));
    let seen = store.seen.lock().expect("the store lock");
    assert_eq!(seen[0].column, Column::User);
    assert_eq!(seen[0].visibility, Visibility::Unrestricted);
}

#[tokio::test]
async fn handler_omits_the_next_link_without_a_lookahead_value() {
    let (status, _, body) = call(
        state(Some(recording_store(values(50))), None),
        &users_uri(""),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let response = list_body(&body);
    assert_eq!(response.data.len(), 50);
    assert!(!response.meta.has_more);
    assert_eq!(response.links.next, None);
}

#[tokio::test]
async fn handler_links_keep_the_filters_and_replace_repeated_page_values() {
    let (status, _, body) = call(
        state(Some(recording_store(values(51))), None),
        &users_uri("&q=acme&page=1&page=1"),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let response = list_body(&body);
    let next = response.links.next.expect("the next link");
    assert!(next.contains("q=acme"));
    assert_eq!(page_occurrences(&next), 1);
    assert_eq!(page_occurrences(&response.links.self_link), 1);
}

#[tokio::test]
async fn handler_scopes_a_non_admin_to_own_user_and_permitted_teams() {
    let scope = recording_scope(&["team-a"]);
    let store = recording_store(values(0));
    let (status, _, _) = call(
        state(Some(Arc::clone(&store)), Some(Arc::clone(&scope))),
        &users_uri(""),
        Some(internal_user(Some("u1"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let visibility = {
        let seen = store.seen.lock().expect("the store lock");
        seen[0].visibility.clone()
    };
    assert_eq!(
        visibility,
        Visibility::Restricted {
            user_id: Some("u1".to_owned()),
            team_ids: vec!["team-a".to_owned()],
        }
    );
    let seen = scope.seen.lock().expect("the scope lock");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].as_deref(), Some("u1"));
}

#[tokio::test]
async fn handler_admin_skips_the_team_lookup() {
    let scope = recording_scope(&["team-a"]);
    let store = recording_store(values(0));
    let (status, _, _) = call(
        state(Some(Arc::clone(&store)), Some(Arc::clone(&scope))),
        &users_uri(""),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(scope.seen.lock().expect("the scope lock").is_empty());
    let seen = store.seen.lock().expect("the store lock");
    assert_eq!(seen[0].visibility, Visibility::Unrestricted);
}

#[tokio::test]
async fn handler_unidentified_caller_gets_the_false_predicate() {
    let store = recording_store(values(0));
    let (status, _, _) = call(
        state(Some(Arc::clone(&store)), Some(recording_scope(&[]))),
        &users_uri(""),
        Some(internal_user(None)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let seen = store.seen.lock().expect("the store lock");
    assert_eq!(
        seen[0].visibility,
        Visibility::Restricted {
            user_id: None,
            team_ids: Vec::new(),
        }
    );
}

#[tokio::test]
async fn handler_without_a_scope_service_narrows_to_own_rows() {
    let store = recording_store(values(0));
    let (status, _, _) = call(
        state(Some(Arc::clone(&store)), None),
        &users_uri(""),
        Some(internal_user(Some("u1"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let seen = store.seen.lock().expect("the store lock");
    assert_eq!(
        seen[0].visibility,
        Visibility::Restricted {
            user_id: Some("u1".to_owned()),
            team_ids: Vec::new(),
        }
    );
}

#[tokio::test]
async fn handler_missing_database_is_503_database_not_connected() {
    let (status, headers, body) = call(state(None, None), &users_uri(""), Some(admin())).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(content_type(&headers), Some(PROBLEM_CONTENT_TYPE));
    let problem = problem_body(&body);
    assert_eq!(problem.r#type, "urn:litellm:error:database-not-connected");
    assert_eq!(problem.title, "Database not connected");
    assert_eq!(problem.status, 503);
    assert_eq!(
        problem.detail,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn handler_store_failure_is_500_internal_server_error() {
    let (status, headers, body) = call(
        state(Some(failing_store()), None),
        &users_uri(""),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(content_type(&headers), Some(PROBLEM_CONTENT_TYPE));
    let problem = problem_body(&body);
    assert_eq!(problem.r#type, "urn:litellm:error:internal-server-error");
    assert_eq!(problem.title, "Internal server error");
    assert_eq!(problem.detail, "Failed to list spend log users.");
}

#[tokio::test]
async fn end_users_failure_names_end_users() {
    let uri = format!("{END_USERS_PATH}?{BOUNDS_URI}");
    let (status, _, body) = call(state(Some(failing_store()), None), &uri, Some(admin())).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        problem_body(&body).detail,
        "Failed to list spend log end users."
    );
}

#[tokio::test]
async fn end_users_route_uses_the_end_user_column() {
    let store = recording_store(values(1));
    let uri = format!("{END_USERS_PATH}?{BOUNDS_URI}");
    let (status, _, body) = call(state(Some(Arc::clone(&store)), None), &uri, Some(admin())).await;
    assert_eq!(status, StatusCode::OK);
    let response = list_body(&body);
    assert!(response.links.self_link.starts_with(END_USERS_PATH));
    let seen = store.seen.lock().expect("the store lock");
    assert_eq!(seen[0].column, Column::EndUser);
}

#[tokio::test]
async fn routes_composes_the_facet_router_from_the_server_state() {
    let state = state_for(&empty_config());
    let response = super::routes(&state)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(users_uri(""))
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::end_users(END_USERS_PATH)]
#[case::users(USERS_PATH)]
fn the_route_gate_admits_each_facet_path(#[case] path: &str) {
    admit(path, "GET").unwrap();
}

#[test]
fn the_route_gate_still_refuses_an_unlisted_facet_path() {
    admit("/management/v1/spend_logs/unknown", "GET")
        .expect_err("only the two facet paths are admitted");
}

#[tokio::test]
async fn handler_without_a_caller_is_401() {
    let (status, _, _) = call(state(None, None), &users_uri(""), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_parameters_are_rejected_before_the_database_check() {
    let (status, headers, body) =
        call(state(None, None), &users_uri("&bogus=1"), Some(admin())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(content_type(&headers), Some(PROBLEM_CONTENT_TYPE));
    let problem = problem_body(&body);
    assert_eq!(problem.r#type, "urn:litellm:error:unknown-query-parameter");
    assert_eq!(problem.detail, "Unrecognized query parameter(s): bogus.");
    assert_eq!(problem.allowed.expect("the allowed names").len(), 5);
}

#[tokio::test]
async fn page_size_101_is_rejected_before_the_database_check() {
    let (status, _, body) = call(
        state(None, None),
        &users_uri("&page_size=101"),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        problem_body(&body).detail,
        "page_size: Input should be less than or equal to 100"
    );
}

#[tokio::test]
async fn handler_page_past_the_native_offset_answers_the_empty_page() {
    let store = recording_store(values(0));
    let uri = users_uri("&page=1000000000000000000");
    let (status, _, body) = call(state(Some(Arc::clone(&store)), None), &uri, Some(admin())).await;
    assert_eq!(status, StatusCode::OK);
    let response = list_body(&body);
    assert!(response.data.is_empty());
    assert!(!response.meta.has_more);
    assert_eq!(response.meta.page, 1_000_000_000_000_000_000);
    assert!(store.seen.lock().expect("the store lock").is_empty());
}

#[tokio::test]
async fn handler_page_at_the_bigint_offset_limit_reaches_the_store() {
    let store = recording_store(values(0));
    let uri = users_uri("&page=9223372036854775808&page_size=1");
    let (status, _, _) = call(state(Some(Arc::clone(&store)), None), &uri, Some(admin())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(store.seen.lock().expect("the store lock").len(), 1);
}

#[tokio::test]
async fn handler_page_past_u64_answers_the_empty_page() {
    let store = recording_store(values(0));
    let uri = users_uri("&page=18446744073709551616");
    let (status, _, body) = call(state(Some(Arc::clone(&store)), None), &uri, Some(admin())).await;
    assert_eq!(status, StatusCode::OK);
    let response = list_body(&body);
    assert!(response.data.is_empty());
    assert_eq!(response.meta.page, u64::MAX);
    assert!(store.seen.lock().expect("the store lock").is_empty());
}

#[tokio::test]
async fn repeated_page_keeps_the_last_value_on_the_route() {
    let (status, _, body) = call(
        state(Some(recording_store(values(0))), None),
        &users_uri("&page=9&page=2"),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list_body(&body).meta.page, 2);
}

#[tokio::test]
async fn an_empty_q_reaches_the_store_as_no_pattern() {
    let store = recording_store(values(0));
    let (status, _, _) = call(
        state(Some(Arc::clone(&store)), None),
        &users_uri("&q="),
        Some(admin()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let seen = store.seen.lock().expect("the store lock");
    assert_eq!(seen[0].pattern, None);
}

#[rstest]
fn replays_the_spend_facet_query_corpus(#[files("fuzz/corpus/spend_facet_query/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("the corpus seed reads");
    drop(query::decode_spend_facet_query_bytes(&bytes));
}
