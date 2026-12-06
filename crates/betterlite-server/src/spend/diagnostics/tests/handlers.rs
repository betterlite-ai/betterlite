use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::{DateTime, Days, TimeZone as _, Utc};
use rstest::rstest;

use crate::cache_activity_routes::error::DATABASE_MISSING_ERROR;
use crate::spend::diagnostics::MAX_REQUEST_BYTES;
use crate::spend::diagnostics::rows::{
    DeploymentExceptionChart, DeploymentExceptionRow, ExceptionChart,
};
use crate::spend::diagnostics::tests::support::{
    DetailBody, InternalBody, ValidationBody, call, day, deployment_row, end_user_row,
    exception_row, fake_refresh, fake_store, fixed_now, master_key, state,
};

const DEPLOYMENT_PATH: &str = "/global/activity/exceptions/deployment";
const EXCEPTIONS_PATH: &str = "/global/activity/exceptions";
const RESET_PATH: &str = "/global/spend/reset";
const REFRESH_PATH: &str = "/global/spend/refresh";
const ALL_END_USERS_PATH: &str = "/global/all_end_users";
const END_USERS_SPEND_PATH: &str = "/global/spend/end_users";
const CHART_QUERY: &str = "?model_group=gpt-4&start_date=2024-01-02&end_date=2024-01-03";
const NO_DB_CONNECTED: &str = "No db connected";
const NO_DB_CONNECTION_ERROR: &str =
    "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys";
const MISSING_DATES_BODY: &str = r#"{"detail":{"error":"Please provide start_date and end_date"}}"#;
const MISSING_MODEL_GROUP_BODY: &str =
    r#"{"detail":[{"type":"missing","loc":["query","model_group"],"msg":"Field required"}]}"#;
const INTERNAL_BODY: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;
const PRISMA_BODY: &str = r#"{"error":{"message":"Prisma Client is not initialized","type":"internal_error","param":"None","code":"401"}}"#;

fn chart_uri(path: &str) -> String {
    format!("{path}{CHART_QUERY}")
}

fn expected_spend_call(start: DateTime<Utc>, end: DateTime<Utc>, api_key: &str) -> String {
    format!(
        "end_user_spend({},{},{api_key})",
        start.to_rfc3339(),
        end.to_rfc3339()
    )
}

#[rstest]
#[case::deployment(Method::GET, DEPLOYMENT_PATH)]
#[case::exceptions(Method::GET, EXCEPTIONS_PATH)]
#[case::reset(Method::POST, RESET_PATH)]
#[case::refresh(Method::POST, REFRESH_PATH)]
#[case::all_end_users(Method::GET, ALL_END_USERS_PATH)]
#[case::end_user_spend(Method::POST, END_USERS_SPEND_PATH)]
#[tokio::test]
async fn every_diagnostics_path_rejects_a_request_without_an_identity(
    #[case] method: Method,
    #[case] path: &str,
) {
    let store = Arc::new(fake_store());
    let refresh = Arc::new(fake_refresh(false));
    let reply = call(
        method,
        path,
        "",
        None,
        state(Some(&store), Some(&refresh), fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(store.calls().is_empty());
}

#[rstest]
#[case::deployment_missing_model_group(
    DEPLOYMENT_PATH,
    "?start_date=2024-01-01&end_date=2024-01-02",
    422,
    MISSING_MODEL_GROUP_BODY
)]
#[case::exceptions_missing_model_group(
    EXCEPTIONS_PATH,
    "?start_date=2024-01-01&end_date=2024-01-02",
    422,
    MISSING_MODEL_GROUP_BODY
)]
#[case::deployment_missing_dates(DEPLOYMENT_PATH, "?model_group=gpt-4", 400, MISSING_DATES_BODY)]
#[case::exceptions_missing_end(
    EXCEPTIONS_PATH,
    "?model_group=gpt-4&start_date=2024-01-01",
    400,
    MISSING_DATES_BODY
)]
#[case::deployment_malformed_start(
    DEPLOYMENT_PATH,
    "?model_group=gpt-4&start_date=2024-13-01&end_date=2024-01-02",
    500,
    INTERNAL_BODY
)]
#[case::exceptions_malformed_end(
    EXCEPTIONS_PATH,
    "?model_group=gpt-4&start_date=2024-01-02&end_date=2024-02-30",
    500,
    INTERNAL_BODY
)]
#[tokio::test]
async fn the_exception_charts_validate_their_query(
    #[case] path: &str,
    #[case] query: &str,
    #[case] status: u16,
    #[case] body: &str,
) {
    let store = Arc::new(fake_store());
    let uri = format!("{path}{query}");
    let reply = call(
        Method::GET,
        &uri,
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status.as_u16(), status);
    assert_eq!(reply.text(), body);
    assert!(store.calls().is_empty());
}

#[rstest]
#[case::deployment(DEPLOYMENT_PATH, 500)]
#[case::exceptions(EXCEPTIONS_PATH, 400)]
#[tokio::test]
async fn a_missing_database_uses_the_route_caught_status(#[case] path: &str, #[case] status: u16) {
    let reply = call(
        Method::GET,
        &chart_uri(path),
        "",
        Some(&master_key()),
        state(None, None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status.as_u16(), status);
    let detail: DetailBody = reply.decode();
    assert_eq!(detail.detail.error, DATABASE_MISSING_ERROR);
}

#[rstest]
#[case::deployment(DEPLOYMENT_PATH, 500)]
#[case::exceptions(EXCEPTIONS_PATH, 400)]
#[tokio::test]
async fn a_chart_store_failure_uses_the_route_caught_status(
    #[case] path: &str,
    #[case] status: u16,
) {
    let mut store = fake_store();
    store.failing = true;
    let store = Arc::new(store);
    let reply = call(
        Method::GET,
        &chart_uri(path),
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status.as_u16(), status);
    let detail: DetailBody = reply.decode();
    assert_eq!(detail.detail.error, NO_DB_CONNECTION_ERROR);
}

#[rstest]
#[case::deployment(DEPLOYMENT_PATH)]
#[case::exceptions(EXCEPTIONS_PATH)]
#[tokio::test]
async fn a_none_chart_result_is_an_empty_array(#[case] path: &str) {
    let store = Arc::new(fake_store());
    let reply = call(
        Method::GET,
        &chart_uri(path),
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "[]");
}

#[rstest]
#[case::deployment(DEPLOYMENT_PATH, "[]")]
#[case::exceptions(
    EXCEPTIONS_PATH,
    r#"{"daily_data":[],"sum_num_rate_limit_exceptions":0}"#
)]
#[tokio::test]
async fn an_empty_chart_result_keeps_the_route_shape(#[case] path: &str, #[case] body: &str) {
    let mut store = fake_store();
    store.deployment = Some(Vec::new());
    store.exceptions = Some(Vec::new());
    let store = Arc::new(store);
    let reply = call(
        Method::GET,
        &chart_uri(path),
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), body);
}

fn ranked_deployment_rows() -> Vec<DeploymentExceptionRow> {
    let mut rows = vec![
        deployment_row("https://alpha", day(1, 23), 2),
        deployment_row("https://alpha", day(1, 22), 1),
        deployment_row("https://beta", day(1, 22), 3),
    ];
    for index in 1_i64..=9_i64 {
        rows.push(deployment_row(
            &format!("https://f{index}"),
            day(1, 22),
            index,
        ));
    }
    rows.push(deployment_row("https://zero", day(1, 22), 0));
    rows
}

#[tokio::test]
async fn the_deployment_chart_ranks_deployments_and_keeps_the_top_ten() {
    let mut store = fake_store();
    store.deployment = Some(ranked_deployment_rows());
    let store = Arc::new(store);
    let reply = call(
        Method::GET,
        &chart_uri(DEPLOYMENT_PATH),
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let charts: Vec<DeploymentExceptionChart> = reply.decode();
    assert_eq!(charts.len(), 10);
    assert_eq!(charts[0].api_base, "https://f9");
    assert_eq!(charts[6].api_base, "https://alpha");
    assert_eq!(charts[7].api_base, "https://beta");
    assert_eq!(charts[8].api_base, "https://f3");
    assert_eq!(charts[9].api_base, "https://f2");
    assert!(
        charts
            .iter()
            .all(|chart| chart.api_base != "https://zero" && chart.api_base != "https://f1")
    );
    assert_eq!(charts[6].sum_num_rate_limit_exceptions, 3);
}

#[tokio::test]
async fn the_deployment_chart_sorts_each_deployments_days() {
    let mut store = fake_store();
    store.deployment = Some(vec![
        deployment_row("https://alpha", day(1, 23), 2),
        deployment_row("https://alpha", day(1, 22), 1),
    ]);
    let store = Arc::new(store);
    let reply = call(
        Method::GET,
        &chart_uri(DEPLOYMENT_PATH),
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let charts: Vec<DeploymentExceptionChart> = reply.decode();
    assert_eq!(charts.len(), 1);
    assert_eq!(charts[0].sum_num_rate_limit_exceptions, 3);
    assert_eq!(charts[0].daily_data.len(), 2);
    assert_eq!(charts[0].daily_data[0].date, "Jan 22");
    assert_eq!(charts[0].daily_data[0].num_rate_limit_exceptions, 1);
    assert_eq!(charts[0].daily_data[1].date, "Jan 23");
    assert_eq!(charts[0].daily_data[1].api_base, "https://alpha");
}

#[tokio::test]
async fn the_ungrouped_chart_sorts_month_day_labels_and_sums() {
    let mut store = fake_store();
    store.exceptions = Some(vec![
        exception_row(day(1, 22), 10),
        exception_row(day(2, 1), 5),
        exception_row(day(1, 23), 12),
    ]);
    let store = Arc::new(store);
    let reply = call(
        Method::GET,
        &chart_uri(EXCEPTIONS_PATH),
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let chart: ExceptionChart = reply.decode();
    assert_eq!(chart.sum_num_rate_limit_exceptions, 27);
    let labels: Vec<&str> = chart
        .daily_data
        .iter()
        .map(|entry| entry.date.as_str())
        .collect();
    assert_eq!(labels, ["Feb 01", "Jan 22", "Jan 23"]);
}

#[tokio::test]
async fn all_end_users_returns_distinct_values_including_null() {
    let mut store = fake_store();
    store.end_users = Some(vec![Some("alice".to_owned()), None, Some("bob".to_owned())]);
    let store = Arc::new(store);
    let reply = call(
        Method::GET,
        ALL_END_USERS_PATH,
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), r#"{"end_users":["alice",null,"bob"]}"#);
}

#[tokio::test]
async fn a_none_end_user_result_is_an_empty_array() {
    let store = Arc::new(fake_store());
    let reply = call(
        Method::GET,
        ALL_END_USERS_PATH,
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "[]");
}

#[rstest]
#[case::absent("", None, None)]
#[case::null("null", None, None)]
#[case::object("{}", None, None)]
#[case::start_only(
    r#"{"startTime":"2024-01-02T03:04:05Z"}"#,
    Some(Utc.with_ymd_and_hms(2024, 1, 2, 3, 4, 5).unwrap()),
    None
)]
#[case::end_only(
    r#"{"endTime":"2024-01-02T03:04:05Z"}"#,
    None,
    Some(Utc.with_ymd_and_hms(2024, 1, 2, 3, 4, 5).unwrap())
)]
#[tokio::test]
async fn the_end_user_report_defaults_each_bound_on_its_own(
    #[case] body: &str,
    #[case] start_time: Option<DateTime<Utc>>,
    #[case] end_time: Option<DateTime<Utc>>,
) {
    let store = Arc::new(fake_store());
    let reply = call(
        Method::POST,
        END_USERS_SPEND_PATH,
        body,
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let start = start_time.unwrap_or_else(|| fixed_now().checked_sub_days(Days::new(30)).unwrap());
    let end = end_time.unwrap_or_else(fixed_now);
    assert_eq!(store.calls(), [expected_spend_call(start, end, "<none>")]);
}

#[tokio::test]
async fn the_end_user_report_keeps_the_api_key_and_returns_the_ranked_rows() {
    let mut rows = fake_store();
    rows.spend = vec![
        end_user_row(Some("alice"), 3, "1.5"),
        end_user_row(None, 2, "0.25"),
    ];
    let store = Arc::new(rows);
    let reply = call(
        Method::POST,
        END_USERS_SPEND_PATH,
        r#"{"api_key":"sk-abc"}"#,
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.text(),
        r#"[{"end_user":"alice","total_count":3,"total_spend":1.5},{"end_user":null,"total_count":2,"total_spend":0.25}]"#
    );
    let calls = store.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].ends_with(",sk-abc)"), "{calls:?}");
}

#[rstest]
#[case::bad_time(r#"{"startTime":"not a time"}"#, "value_error", &["body", "startTime"])]
#[case::bad_key(r#"{"api_key":5}"#, "value_error", &["body", "api_key"])]
#[case::not_json("{nope", "json_invalid", &["body"])]
#[case::trailing("{} {}", "json_invalid", &["body"])]
#[tokio::test]
async fn an_invalid_end_user_body_is_a_422_for_the_field(
    #[case] body: &str,
    #[case] kind: &str,
    #[case] loc: &[&str],
) {
    let store = Arc::new(fake_store());
    let reply = call(
        Method::POST,
        END_USERS_SPEND_PATH,
        body,
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let problem: ValidationBody = reply.decode();
    assert_eq!(problem.detail.len(), 1);
    assert_eq!(problem.detail[0].kind, kind);
    let expected: Vec<String> = loc.iter().map(|part| (*part).to_owned()).collect();
    assert_eq!(problem.detail[0].loc, expected);
    assert!(!problem.detail[0].msg.is_empty());
    assert!(store.calls().is_empty());
}

#[rstest]
#[case::all(Method::GET, ALL_END_USERS_PATH)]
#[case::spend(Method::POST, END_USERS_SPEND_PATH)]
#[tokio::test]
async fn the_end_user_routes_without_a_database_are_a_500_detail(
    #[case] method: Method,
    #[case] path: &str,
) {
    let reply = call(
        method,
        path,
        "",
        Some(&master_key()),
        state(None, None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let detail: DetailBody = reply.decode();
    assert_eq!(detail.detail.error, NO_DB_CONNECTED);
}

#[tokio::test]
async fn a_body_over_two_kilobytes_is_read_the_same() {
    let store = Arc::new(fake_store());
    let body = format!("{{}}{}", " ".repeat(4096));
    let reply = call(
        Method::POST,
        END_USERS_SPEND_PATH,
        &body,
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn a_body_over_one_mebibyte_is_rejected_before_decoding() {
    let store = Arc::new(fake_store());
    let body = format!("{{}}{}", " ".repeat(MAX_REQUEST_BYTES));
    let reply = call(
        Method::POST,
        END_USERS_SPEND_PATH,
        &body,
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(store.calls().is_empty());
}

#[tokio::test]
async fn an_end_user_store_failure_is_the_internal_error() {
    let mut store = fake_store();
    store.failing = true;
    let store = Arc::new(store);
    let reply = call(
        Method::POST,
        END_USERS_SPEND_PATH,
        "{}",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let body: InternalBody = reply.decode();
    assert_eq!(body.error.message, "Internal server error");
    assert_eq!(body.error.kind, "internal_server_error");
}

#[tokio::test]
async fn reset_writes_keys_then_teams_and_reports_success() {
    let store = Arc::new(fake_store());
    let reply = call(
        Method::POST,
        RESET_PATH,
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.text(),
        r#"{"message":"Spend for all API Keys and Teams reset successfully","status":"success"}"#
    );
    assert_eq!(store.calls(), ["reset_key_spends", "reset_team_spends"]);
}

#[tokio::test]
async fn a_team_reset_failure_keeps_the_key_reset() {
    let mut store = fake_store();
    store.team_write_fails = true;
    let store = Arc::new(store);
    let reply = call(
        Method::POST,
        RESET_PATH,
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.text(), INTERNAL_BODY);
    assert_eq!(store.calls(), ["reset_key_spends", "reset_team_spends"]);
}

#[tokio::test]
async fn a_key_reset_failure_stops_before_the_team_write() {
    let mut store = fake_store();
    store.failing = true;
    let store = Arc::new(store);
    let reply = call(
        Method::POST,
        RESET_PATH,
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.text(), INTERNAL_BODY);
    assert_eq!(store.calls(), ["reset_key_spends"]);
}

#[rstest]
#[case::reset(RESET_PATH)]
#[case::refresh(REFRESH_PATH)]
#[tokio::test]
async fn the_spend_maintenance_routes_without_a_database_are_the_proxy_exception(
    #[case] path: &str,
) {
    let reply = call(
        Method::POST,
        path,
        "",
        Some(&master_key()),
        state(None, None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.text(), PRISMA_BODY);
}

#[rstest]
#[case::missing(None)]
#[case::plain_view(Some("r"))]
#[tokio::test]
async fn refresh_returns_null_unless_the_relation_is_a_materialized_view(
    #[case] relkind: Option<&str>,
) {
    let mut store = fake_store();
    store.relkind = relkind.map(str::to_owned);
    let store = Arc::new(store);
    let refresh = Arc::new(fake_refresh(false));
    let reply = call(
        Method::POST,
        REFRESH_PATH,
        "",
        Some(&master_key()),
        state(Some(&store), Some(&refresh), fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "null");
    assert_eq!(store.calls(), ["monthly_global_spend_relkind"]);
    assert!(refresh.calls().is_empty());
}

#[tokio::test]
async fn a_probe_failure_reads_as_no_view() {
    let mut store = fake_store();
    store.failing = true;
    let store = Arc::new(store);
    let refresh = Arc::new(fake_refresh(false));
    let reply = call(
        Method::POST,
        REFRESH_PATH,
        "",
        Some(&master_key()),
        state(Some(&store), Some(&refresh), fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "null");
    assert!(refresh.calls().is_empty());
}

#[rstest]
#[case::refreshed(
    false,
    r#"{"message":"MonthlyGlobalSpend view refreshed","status":"success"}"#
)]
#[case::failed(
    true,
    r#"{"message":"Failed to refresh materialized view","status":"failure"}"#
)]
#[tokio::test]
async fn refresh_reports_success_and_failure_with_200(#[case] failure: bool, #[case] body: &str) {
    let mut store = fake_store();
    store.relkind = Some("m".to_owned());
    let store = Arc::new(store);
    let refresh = Arc::new(fake_refresh(failure));
    let reply = call(
        Method::POST,
        REFRESH_PATH,
        "",
        Some(&master_key()),
        state(Some(&store), Some(&refresh), fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), body);
    assert_eq!(store.calls(), ["monthly_global_spend_relkind"]);
    assert_eq!(refresh.calls(), ["refresh_monthly_global_spend"]);
}

#[tokio::test]
async fn a_missing_refresh_connection_answers_the_failure_body() {
    let mut store = fake_store();
    store.relkind = Some("m".to_owned());
    let store = Arc::new(store);
    let reply = call(
        Method::POST,
        REFRESH_PATH,
        "",
        Some(&master_key()),
        state(Some(&store), None, fixed_now()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.text(),
        r#"{"message":"Failed to refresh materialized view","status":"failure"}"#
    );
    assert_eq!(store.calls(), ["monthly_global_spend_relkind"]);
}
