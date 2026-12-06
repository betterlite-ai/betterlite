use std::sync::Arc;

use axum::http::StatusCode;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::spend::activity::rows::{ActivityRow, ModelReport, ProviderSpend};

use super::support::{
    FakeStore, admin, admin_viewer, call, decimal, deployments, failing_deployments, failing_store,
    internal, internal_without_user, key_principal, master_key, midnight, model_row, org_admin,
    spend_row, state, store,
};

const ACTIVITY: &str = "/global/activity";
const MODEL: &str = "/global/activity/model";
const PROVIDER: &str = "/global/spend/provider";
const DATES: &str = "?start_date=2024-01-01&end_date=2024-01-31";
const MISSING_DATES_BODY: &str = r#"{"detail":{"error":"Please provide start_date and end_date"}}"#;
const DATABASE_MISSING_BODY: &str = r#"{"detail":{"error":"Database not connected. Connect a database to your proxy - https://docs.litellm.ai/docs/simple_proxy#managing-auth---virtual-keys"}}"#;
const INTERNAL_ERROR_BODY: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;
const QUERY_FAILED_BODY: &str = r#"{"detail":{"error":"No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"}}"#;
const NO_USER_ID_500: &str = r#"{"detail":{"error":"500: {'error': 'No user_id found'}"}}"#;
const NO_USER_ID_400: &str = r#"{"detail":{"error":"400: {'error': 'No user_id found'}"}}"#;

fn all_routes() -> Arc<FakeStore> {
    store(Some(Vec::new()), Some(Vec::new()), Some(Vec::new()))
}

#[rstest]
#[case::activity(ACTIVITY)]
#[case::model(MODEL)]
#[case::provider(PROVIDER)]
#[tokio::test]
async fn a_request_without_an_identity_answers_401(#[case] path: &str) {
    let store = all_routes();
    let reply = call(&format!("{path}{DATES}"), None, state(Some(&store), None)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(store.calls().is_empty());
}

#[rstest]
#[case::activity_absent(ACTIVITY, "")]
#[case::activity_start_only(ACTIVITY, "?start_date=2024-01-01")]
#[case::model_absent(MODEL, "")]
#[case::model_end_only(MODEL, "?end_date=2024-01-31")]
#[case::provider_absent(PROVIDER, "")]
#[case::provider_end_only(PROVIDER, "?end_date=2024-01-31")]
#[tokio::test]
async fn missing_dates_answer_400_before_the_database_check(
    #[case] path: &str,
    #[case] query: &str,
) {
    let reply = call(
        &format!("{path}{query}"),
        Some(&master_key()),
        state(None, None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.text(), MISSING_DATES_BODY);
}

#[rstest]
#[case::activity_bad_month(ACTIVITY, "?start_date=2024-13-01&end_date=2024-01-31")]
#[case::activity_bad_day(ACTIVITY, "?start_date=2024-01-32&end_date=2024-01-31")]
#[case::activity_empty_start(ACTIVITY, "?start_date=&end_date=2024-01-31")]
#[case::activity_time_in_start(ACTIVITY, "?start_date=2024-01-01T00:00:00&end_date=2024-01-31")]
#[case::activity_bad_end(ACTIVITY, "?start_date=2024-01-01&end_date=02/30/2024")]
#[case::model_bad_start(MODEL, "?start_date=2024-00-01&end_date=2024-01-31")]
#[case::provider_bad_end(PROVIDER, "?start_date=2024-01-01&end_date=2024-02-30")]
#[tokio::test]
async fn a_malformed_date_answers_the_internal_error_envelope(
    #[case] path: &str,
    #[case] query: &str,
) {
    let reply = call(
        &format!("{path}{query}"),
        Some(&master_key()),
        state(None, None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.text(), INTERNAL_ERROR_BODY);
}

#[rstest]
#[case::activity(ACTIVITY, StatusCode::BAD_REQUEST)]
#[case::model(MODEL, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::provider(PROVIDER, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn a_missing_database_answers_the_routes_caught_status(
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let reply = call(
        &format!("{path}{DATES}"),
        Some(&master_key()),
        state(None, None),
    )
    .await;
    assert_eq!(reply.status, expected);
    assert_eq!(reply.text(), DATABASE_MISSING_BODY);
}

#[rstest]
#[case::activity(ACTIVITY, StatusCode::BAD_REQUEST, NO_USER_ID_500)]
#[case::model(MODEL, StatusCode::INTERNAL_SERVER_ERROR, NO_USER_ID_500)]
#[case::provider(PROVIDER, StatusCode::BAD_REQUEST, NO_USER_ID_400)]
#[tokio::test]
async fn an_internal_caller_without_a_user_id_is_a_caught_error(
    #[case] path: &str,
    #[case] expected: StatusCode,
    #[case] body: &str,
) {
    let store = all_routes();
    let reply = call(
        &format!("{path}{DATES}"),
        Some(&internal_without_user()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, expected);
    assert_eq!(reply.text(), body);
    assert!(store.calls().is_empty());
}

#[rstest]
#[case::activity(ACTIVITY, StatusCode::BAD_REQUEST)]
#[case::model(MODEL, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::provider(PROVIDER, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn the_database_check_precedes_the_missing_user_error(
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let reply = call(
        &format!("{path}{DATES}"),
        Some(&internal_without_user()),
        state(None, None),
    )
    .await;
    assert_eq!(reply.status, expected);
    assert_eq!(reply.text(), DATABASE_MISSING_BODY);
}

#[rstest]
#[case::activity(ACTIVITY, "activity")]
#[case::model(MODEL, "model_activity")]
#[case::provider(PROVIDER, "provider_spend")]
#[tokio::test]
async fn internal_users_query_only_their_own_rows(#[case] path: &str, #[case] method: &str) {
    let store = all_routes();
    let reply = call(
        &format!("{path}{DATES}"),
        Some(&internal("u1")),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        store.calls(),
        vec![format!(
            "{method}(user(u1)@2024-01-01T00:00:00+00:00,2024-01-31T00:00:00+00:00)"
        )]
    );
}

#[tokio::test]
async fn the_view_only_internal_role_also_queries_its_own_rows() {
    let store = all_routes();
    let holder = key_principal(r#"{"user_id":"u1","user_role":"internal_user_view_only"}"#);
    let reply = call(
        &format!("{ACTIVITY}{DATES}"),
        Some(&holder),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        store.calls(),
        vec![String::from(
            "activity(user(u1)@2024-01-01T00:00:00+00:00,2024-01-31T00:00:00+00:00)"
        )]
    );
}

#[rstest]
#[case::proxy_admin("proxy_admin")]
#[case::proxy_admin_viewer("proxy_admin_viewer")]
#[case::org_admin("org_admin")]
#[case::team("team")]
#[case::customer("customer")]
#[tokio::test]
async fn every_other_admitted_role_queries_every_row(#[case] role: &str) {
    let holder = match role {
        "proxy_admin" => admin(),
        "proxy_admin_viewer" => admin_viewer(),
        "org_admin" => org_admin(),
        other => key_principal(&format!(r#"{{"user_id":"u1","user_role":"{other}"}}"#)),
    };
    let store = all_routes();
    let reply = call(
        &format!("{ACTIVITY}{DATES}"),
        Some(&holder),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        store.calls(),
        vec![String::from(
            "activity(global@2024-01-01T00:00:00+00:00,2024-01-31T00:00:00+00:00)"
        )]
    );
}

#[rstest]
#[case::single_digit_dates(
    "?start_date=2024-1-5&end_date=2024-1-31",
    "2024-01-05T00:00:00+00:00",
    "2024-01-31T00:00:00+00:00"
)]
#[case::reversed_dates(
    "?start_date=2024-02-01&end_date=2024-01-01",
    "2024-02-01T00:00:00+00:00",
    "2024-01-01T00:00:00+00:00"
)]
#[case::longer_than_a_year(
    "?start_date=2020-01-01&end_date=2024-12-31",
    "2020-01-01T00:00:00+00:00",
    "2024-12-31T00:00:00+00:00"
)]
#[tokio::test]
async fn the_dates_bind_as_utc_midnights_without_range_checks(
    #[case] query: &str,
    #[case] start: &str,
    #[case] end: &str,
) {
    let store = all_routes();
    let reply = call(
        &format!("{ACTIVITY}{query}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        store.calls(),
        vec![format!("activity(global@{start},{end})")]
    );
}

#[tokio::test]
async fn a_none_result_answers_an_empty_array_and_no_rows_answer_the_empty_aggregate() {
    let missing = store(None, Some(Vec::new()), Some(Vec::new()));
    let reply = call(
        &format!("{ACTIVITY}{DATES}"),
        Some(&master_key()),
        state(Some(&missing), None),
    )
    .await;
    assert_eq!(reply.text(), "[]");
    let empty = all_routes();
    let empty_reply = call(
        &format!("{ACTIVITY}{DATES}"),
        Some(&master_key()),
        state(Some(&empty), None),
    )
    .await;
    assert_eq!(
        empty_reply.text(),
        r#"{"daily_data":[],"sum_api_requests":0,"sum_total_tokens":0}"#
    );
}

#[tokio::test]
async fn activity_sorts_labels_as_text_and_sums_the_columns() {
    let rows = vec![
        ActivityRow {
            date: midnight(1, 10),
            api_requests: 2,
            total_tokens: 100,
        },
        ActivityRow {
            date: midnight(2, 1),
            api_requests: 3,
            total_tokens: 50,
        },
        ActivityRow {
            date: midnight(1, 5),
            api_requests: 1,
            total_tokens: 7,
        },
    ];
    let store = store(Some(rows), Some(Vec::new()), Some(Vec::new()));
    let reply = call(
        &format!("{ACTIVITY}{DATES}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.text(),
        r#"{"daily_data":[{"date":"Feb 01","api_requests":3,"total_tokens":50},{"date":"Jan 05","api_requests":1,"total_tokens":7},{"date":"Jan 10","api_requests":2,"total_tokens":100}],"sum_api_requests":6,"sum_total_tokens":157}"#
    );
}

#[tokio::test]
async fn model_activity_ranks_ten_groups_by_descending_request_count() {
    let mut rows = vec![
        model_row(Some("gpt"), midnight(2, 1), 3, 30),
        model_row(Some("gpt"), midnight(1, 10), 2, 20),
        model_row(None, midnight(1, 1), 1, 10),
    ];
    rows.extend((0_u32..10).map(|index| {
        let model = format!("m{index}");
        model_row(Some(&model), midnight(1, 1), 1, 1)
    }));
    let store = store(Some(Vec::new()), Some(rows), Some(Vec::new()));
    let reply = call(
        &format!("{MODEL}{DATES}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let reports: Vec<ModelReport> = reply.decode();
    let models: Vec<Option<&str>> = reports
        .iter()
        .map(|report| report.model.as_deref())
        .collect();
    assert_eq!(
        models,
        vec![
            Some("gpt"),
            None,
            Some("m0"),
            Some("m1"),
            Some("m2"),
            Some("m3"),
            Some("m4"),
            Some("m5"),
            Some("m6"),
            Some("m7"),
        ]
    );
}

#[tokio::test]
async fn model_activity_sorts_each_groups_days_and_sums_them() {
    let rows = vec![
        model_row(Some("gpt"), midnight(2, 1), 3, 30),
        model_row(Some("gpt"), midnight(1, 10), 2, 20),
    ];
    let store = store(Some(Vec::new()), Some(rows), Some(Vec::new()));
    let reply = call(
        &format!("{MODEL}{DATES}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let reports: Vec<ModelReport> = reply.decode();
    let days: Vec<&str> = reports[0]
        .daily_data
        .iter()
        .map(|entry| entry.date.as_str())
        .collect();
    assert_eq!(days, vec!["Feb 01", "Jan 10"]);
    assert_eq!(
        (reports[0].sum_api_requests, reports[0].sum_total_tokens),
        (5, 50)
    );
}

#[tokio::test]
async fn model_activity_keeps_the_group_on_each_daily_entry() {
    let rows = vec![model_row(Some("gpt"), midnight(1, 10), 2, 20)];
    let store = store(Some(Vec::new()), Some(rows), Some(Vec::new()));
    let reply = call(
        &format!("{MODEL}{DATES}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.text(),
        r#"[{"model":"gpt","daily_data":[{"model_group":"gpt","date":"Jan 10","api_requests":2,"total_tokens":20}],"sum_api_requests":2,"sum_total_tokens":20}]"#
    );
}

#[tokio::test]
async fn model_activity_no_rows_answers_an_empty_array() {
    let store = all_routes();
    let reply = call(
        &format!("{MODEL}{DATES}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "[]");
}

#[tokio::test]
async fn a_none_model_result_answers_an_empty_array() {
    let store = store(Some(Vec::new()), None, Some(Vec::new()));
    let reply = call(
        &format!("{MODEL}{DATES}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "[]");
}

#[rstest]
#[case::activity(ACTIVITY, StatusCode::BAD_REQUEST)]
#[case::model(MODEL, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::provider(PROVIDER, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn a_failing_query_answers_the_routes_caught_status(
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let store = failing_store();
    let reply = call(
        &format!("{path}{DATES}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, expected);
    assert_eq!(reply.text(), QUERY_FAILED_BODY);
}

#[tokio::test]
async fn provider_spend_combines_resolved_deployments_in_first_contribution_order() {
    let rows = vec![
        spend_row("m1", "1.5"),
        spend_row("m2", "2.25"),
        spend_row("m1", "0.25"),
        spend_row("gone", "9.99"),
        spend_row("unknown", "4"),
    ];
    let store = store(Some(Vec::new()), Some(Vec::new()), Some(rows));
    let lookup = deployments(&[("m1", "zeta"), ("m2", "alpha")]);
    let reply = call(
        &format!("{PROVIDER}{DATES}"),
        Some(&master_key()),
        state(Some(&store), Some(&lookup)),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let spending: Vec<ProviderSpend> = reply.decode();
    let named: Vec<(&str, Decimal)> = spending
        .iter()
        .map(|entry| (entry.provider.as_str(), entry.spend))
        .collect();
    assert_eq!(
        named,
        vec![("zeta", decimal("1.75")), ("alpha", decimal("2.25"))]
    );
    assert_eq!(lookup.calls(), vec!["m1", "m2", "m1", "gone", "unknown"]);
}

#[tokio::test]
async fn provider_spend_without_a_live_router_answers_an_empty_array() {
    let store = store(
        Some(Vec::new()),
        Some(Vec::new()),
        Some(vec![spend_row("m1", "1")]),
    );
    let reply = call(
        &format!("{PROVIDER}{DATES}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "[]");
}

#[tokio::test]
async fn provider_spend_writes_integral_money_as_a_python_float() {
    let store = store(
        Some(Vec::new()),
        Some(Vec::new()),
        Some(vec![spend_row("m1", "3")]),
    );
    let lookup = deployments(&[("m1", "zeta")]);
    let reply = call(
        &format!("{PROVIDER}{DATES}"),
        Some(&master_key()),
        state(Some(&store), Some(&lookup)),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), r#"[{"provider":"zeta","spend":3.0}]"#);
}

#[tokio::test]
async fn a_none_provider_result_answers_an_empty_array() {
    let store = store(Some(Vec::new()), Some(Vec::new()), None);
    let reply = call(
        &format!("{PROVIDER}{DATES}"),
        Some(&master_key()),
        state(Some(&store), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "[]");
}

#[tokio::test]
async fn a_failing_deployment_lookup_is_a_caught_error() {
    let store = store(
        Some(Vec::new()),
        Some(Vec::new()),
        Some(vec![spend_row("m1", "1")]),
    );
    let lookup = failing_deployments();
    let reply = call(
        &format!("{PROVIDER}{DATES}"),
        Some(&master_key()),
        state(Some(&store), Some(&lookup)),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.text(),
        r#"{"detail":{"error":"the catalog index points at row 0, which is not in the model list"}}"#
    );
}
