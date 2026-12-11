#![cfg(test)]

use super::query::decode_requests_query;
use rstest::rstest;

#[rstest]
#[case::naive("2026-01-02T03:04:05", "2026-01-02T03:04:05+00:00")]
#[case::offset("2026-01-02T04:04:05%2B01:00", "2026-01-02T03:04:05+00:00")]
#[case::unix("0", "1970-01-01T00:00:00+00:00")]
#[case::date("2026-01-02", "2026-01-02T00:00:00+00:00")]
#[case::fraction("0.25", "1970-01-01T00:00:00.250+00:00")]
fn datetime_defaults(#[case] input: &str, #[case] expected: &str) {
    let raw = format!("start_date={input}&end_date={input}");
    let query = decode_requests_query(raw.as_bytes()).unwrap();
    assert_eq!(query.start_date.to_rfc3339(), expected);
    assert_eq!(query.start_date, query.end_date);
    assert_eq!(query.page_size, 50);
    assert_eq!(query.filter, super::query::Filter::All);
    assert!(query.cursor_start_time.is_none());
    assert!(query.cursor_request_id.is_none());
}

#[rstest]
#[case::missing("")]
#[case::unknown("start_date=0&end_date=0&unexpected=true")]
#[case::missing_end("start_date=0")]
#[case::bad_date("start_date=bad&end_date=0")]
#[case::zero("start_date=0&end_date=0&page_size=0")]
#[case::too_many("start_date=0&end_date=0&page_size=101")]
#[case::negative("start_date=0&end_date=0&page_size=-1")]
#[case::not_integer("start_date=0&end_date=0&page_size=1.5")]
#[case::bad_filter("start_date=0&end_date=0&filter=other")]
#[case::empty_cursor("start_date=0&end_date=0&cursor_request_id=")]
#[case::bad_cursor("start_date=0&end_date=0&cursor_start_time=bad")]
fn invalid_query(#[case] raw: &str) {
    assert!(decode_requests_query(raw.as_bytes()).is_err());
}

#[rstest]
#[case::one(1)]
#[case::hundred(100)]
fn page_bounds(#[case] size: u16) {
    let raw = format!(
        "start_date=0&end_date=0&page_size={size}&filter=hits&cursor_start_time=0&cursor_request_id=id"
    );
    let query = decode_requests_query(raw.as_bytes()).unwrap();
    assert_eq!(query.page_size, size);
    assert_eq!(query.filter, super::query::Filter::Hits);
    assert_eq!(query.cursor_start_time, Some(query.start_date));
    assert_eq!(query.cursor_request_id.as_deref(), Some("id"));
}

#[test]
fn replays_the_caching_requests_query_corpus() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/caching_requests_query");
    for entry in std::fs::read_dir(path).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        let _result = decode_requests_query(&bytes);
    }
}

use super::{RawRows, RequestsState, page, rows::Row, validate};
use crate::prompt_cache_routes::fixtures::Fixture;
use axum::response::IntoResponse as _;
use betterlite_db::postgres_store::{errors::DbError, rows::Query};

struct Database;
#[async_trait::async_trait]
impl RawRows for Database {
    async fn query(&self, _query: &Query<'_>) -> Result<Vec<String>, DbError> {
        Ok(Vec::new())
    }
}

#[rstest]
#[case::admin_first((false, false), "&cursor_request_id=x", 403)]
#[case::pair_before_database((true, false), "&cursor_request_id=x", 400)]
#[case::time_without_id((true, true), "&cursor_start_time=0", 400)]
#[case::database_before_dates((true, false), "", 500)]
#[case::date_order((true, true), "", 400)]
#[tokio::test]
async fn validation_order(#[case] access: (bool, bool), #[case] suffix: &str, #[case] status: u16) {
    let raw = format!("start_date=2&end_date=1{suffix}");
    let query = decode_requests_query(raw.as_bytes()).unwrap();
    let database: Option<&dyn RawRows> = if access.1 { Some(&Database) } else { None };
    let response = validate(&query, access.0, database)
        .unwrap_err()
        .into_response();
    assert_eq!(response.status().as_u16(), status);
    let body = axum::body::to_bytes(response.into_body(), 1000)
        .await
        .unwrap();
    assert!(std::str::from_utf8(&body).unwrap().contains("detail"));
}

#[test]
fn equal_dates_are_allowed() {
    let query = decode_requests_query(b"start_date=0&end_date=0").unwrap();
    validate(&query, true, Some(&Database)).unwrap();
}

fn row(id: &str) -> Row {
    serde_json::from_str(&format!(r#"{{"request_id":"{id}","start_time":"2026-01-02T03:04:05","end_time":"2026-01-02T03:04:06Z","model":"claude","model_id":"d1","custom_llm_provider":"anthropic","spend":0.125,"usage_object":{{"prompt_tokens":10,"cache_read_input_tokens":4,"cache_creation_input_tokens":2}},"gateway_marker":"d1","cost_breakdown":{{}}}}"#)).unwrap()
}

#[rstest]
#[case::more(3, true, Some("b"))]
#[case::exact(2, false, None)]
#[case::short(1, false, None)]
#[case::empty(0, false, None)]
#[tokio::test]
async fn rows_and_paging(#[case] count: usize, #[case] more: bool, #[case] cursor: Option<&str>) {
    let rows = ["c", "b", "a"].into_iter().take(count).map(row).collect();
    let query = decode_requests_query(b"start_date=0&end_date=1&page_size=2").unwrap();
    let state = RequestsState {
        database: None,
        pricing: Fixture::default(),
        timezones: jiff::tz::TimeZoneDatabase::none(),
    };
    let response = page(rows, &query, &state).await.unwrap();
    assert_eq!(response.requests.len(), count.min(2));
    assert_eq!(response.page_size, 2);
    assert_eq!(response.has_more, more);
    assert_eq!(
        response
            .next_cursor
            .as_ref()
            .map(|value| value.request_id.as_str()),
        cursor
    );
    if let Some(first) = response.requests.first() {
        assert_displayed_row(first);
    }
    if let Some(next) = response.next_cursor {
        assert_eq!(
            next.start_time,
            response.requests.last().unwrap().start_time
        );
    }
}

#[tokio::test]
async fn reads_savings_from_current_deployment() {
    let mut pricing = Fixture::default();
    let mut price = betterlite_models::price_lookup::PricedModel::default();
    price.record = serde_json::from_str(r#"{"input_cost_per_token":1,"cache_read_input_token_cost":0.1,"cache_creation_input_token_cost":1.25}"#).unwrap();
    pricing.price = Some(price);
    let result = super::rows::map_row(row("id"), &pricing, &jiff::tz::TimeZoneDatabase::none())
        .await
        .unwrap();
    assert_eq!(result.net_savings, Some(rust_decimal::Decimal::new(31, 1)));
}

#[tokio::test]
async fn listing_route_auth_and_validation() {
    use axum::{body::Body, http::Request};
    use betterlite_server_base::auth_context::testing::master_caller;
    use tower::ServiceExt as _;
    let route = crate::prompt_cache_routes::fixtures::routes(
        crate::prompt_cache_routes::fixtures::Mode::Ready,
    );
    let unauthenticated = route
        .clone()
        .oneshot(
            Request::get(crate::prompt_cache_routes::REQUESTS_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), 401);
    let invalid = route
        .clone()
        .oneshot(
            Request::get(crate::prompt_cache_routes::REQUESTS_PATH)
                .extension(master_caller())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(invalid.status(), 422);
    let response = route
        .oneshot(
            Request::get(format!(
                "{}?start_date=0&end_date=1",
                crate::prompt_cache_routes::REQUESTS_PATH
            ))
            .extension(master_caller())
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
}

struct BoundQuery;
#[async_trait::async_trait]
impl RawRows for BoundQuery {
    async fn query(&self, query: &Query<'_>) -> Result<Vec<String>, DbError> {
        let values = query
            .parameters
            .iter()
            .map(|parameter| format!("{parameter:?}"))
            .collect::<Vec<_>>();
        assert_eq!(
            values,
            [
                "\"1970-01-01T00:00:00+00:00\"",
                "\"1970-01-01T00:00:01+00:00\"",
                "3",
                "Some(\"1970-01-01T00:00:00+00:00\")",
                "Some(\"x' OR true\")"
            ]
        );
        assert!(!query.sql.contains("x' OR true"));
        Ok(vec!["returned".to_owned()])
    }
}

#[tokio::test]
async fn values_are_bound_and_limit_has_extra_row() {
    let query = decode_requests_query(b"start_date=0&end_date=1&page_size=2&cursor_start_time=0&cursor_request_id=x%27%20OR%20true").unwrap();
    assert_eq!(
        super::fetch(&BoundQuery, &query).await.unwrap(),
        ["returned"]
    );
}

#[rstest]
#[case::below(65_535, true)]
#[case::at(65_536, true)]
#[case::above(65_537, false)]
fn query_size_limit(#[case] length: usize, #[case] accepted: bool) {
    let mut raw = "start_date=0&end_date=1&cursor_request_id=".to_owned();
    raw.push_str(&"x".repeat(length.saturating_sub(raw.len())));
    assert_eq!(decode_requests_query(raw.as_bytes()).is_ok(), accepted);
}

fn assert_displayed_row(first: &super::rows::PromptCachingRequest) {
    assert_eq!(first.request_id, "c");
    assert_eq!(first.model, "claude");
    assert!(first.gateway_injected);
    assert_eq!(first.cache_read_tokens, 4);
    assert_eq!(first.cache_creation_tokens, 2);
    assert_eq!(first.spend, rust_decimal::Decimal::new(125, 3));
    assert!(first.net_savings.is_none());
    assert!(
        serde_json::to_string(first)
            .unwrap()
            .contains("2026-01-02T03:04:05Z")
    );
}
