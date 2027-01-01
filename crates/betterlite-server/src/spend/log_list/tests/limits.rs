use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http::proxy::base_builder;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::routes::tests::{ReplicaPair, router, state_over};

// The dashboard seed stops at 256 logs. Distinct start times make the last page deterministic.
const LOGS: &str = r#"
INSERT INTO "LiteLLM_SpendLogs"
    (request_id, call_type, api_key, "user", "startTime", "endTime", session_id)
SELECT 'r' || n, 'acompletion',
       CASE WHEN n <= 9999 THEN 'common' ELSE 'other' END,
       CASE WHEN n <= 10000 THEN 'alice' ELSE 'bob' END,
       timestamp '2026-07-14' + n * interval '1 second',
       timestamp '2026-07-14' + (n + 1) * interval '1 second',
       'session-' || n
FROM generate_series(1, 10001) AS n;
"#;

#[derive(Deserialize)]
struct Log {
    request_id: String,
    session_total_count: Option<usize>,
}

#[derive(Deserialize)]
struct Rows {
    data: Vec<Log>,
    total: usize,
}

#[derive(Deserialize)]
struct Page {
    data: Vec<Log>,
    total: usize,
    total_is_capped: bool,
    total_pages: usize,
}

async fn get<T>(address: SocketAddr, suffix: &str) -> (HeaderMap, T)
where
    T: DeserializeOwned,
{
    let response = base_builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
        .get(format!("http://{address}/spend/logs{suffix}"))
        .bearer_auth("sk-master")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{suffix}");
    let headers = response.headers().clone();
    let body = response.bytes().await.unwrap();
    (headers, serde_json::from_slice(&body).unwrap())
}

async fn check_exports(address: SocketAddr) {
    let header = "x-litellm-spend-logs-truncated";
    let (below, short) = get::<Vec<Log>>(address, "?api_key=common").await;
    assert_eq!(short.len(), 9_999);
    assert!(!below.contains_key(header));
    let (exact, full) = get::<Vec<Log>>(address, "?user_id=alice").await;
    assert_eq!(full.len(), 10_000);
    assert_eq!(exact[header], "true");
    assert_eq!(full.last().unwrap().request_id, "r1");
    let (above, truncated) = get::<Vec<Log>>(address, "").await;
    assert_eq!(truncated.len(), 10_000);
    assert_eq!(above[header], "true");
    assert_eq!(truncated.first().unwrap().request_id, "r10001");
    assert_eq!(truncated.last().unwrap().request_id, "r2");
}

async fn check_flat_pages(address: SocketAddr) {
    let flat = "/v2?start_date=2026-07-14&end_date=2026-07-15&page_size=1";
    let (_, exact) = get::<Page>(address, &format!("{flat}&user_id=alice&page=10000")).await;
    assert_eq!(exact.total, 10_000);
    assert!(!exact.total_is_capped);
    assert_eq!(exact.data[0].request_id, "r1");
    // The flat query caps the count but still serves the row above the cap.
    let (_, above) = get::<Page>(address, &format!("{flat}&page=10001")).await;
    assert_eq!(above.total, 10_000);
    assert!(above.total_is_capped);
    assert_eq!(above.total_pages, 10_000);
    assert_eq!(above.data[0].request_id, "r1");
}

async fn check_grouped_page(address: SocketAddr) {
    // The grouped UI also trims the last page to the capped count.
    let (_, grouped) = get::<Page>(
        address,
        "/ui?start_date=2026-07-14%2000:00:00&end_date=2026-07-15%2000:00:00&group_by_session=true&page_size=3&page=3334",
    )
    .await;
    assert_eq!(grouped.total, 10_000);
    assert!(grouped.total_is_capped);
    assert_eq!(grouped.total_pages, 3_334);
    assert_eq!(grouped.data.len(), 1);
    assert_eq!(grouped.data[0].request_id, "r2");
}

async fn serve(databases: &ReplicaPair) -> (SocketAddr, JoinSet<()>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master\n")
    .unwrap();
    let state = state_over(&config, Some(databases.stores.clone()));
    let application = router(state, Router::new(), Router::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let service = application.into_make_service_with_connect_info::<SocketAddr>();
        axum::serve(listener, service).await.unwrap();
    });
    (address, tasks)
}

#[tokio::test]
async fn legacy_exports_and_paginated_counts_at_ten_thousand_rows_over_http() {
    let databases = ReplicaPair::open().await;
    databases.seed(LOGS).await;
    let (address, mut tasks) = serve(&databases).await;
    check_exports(address).await;
    check_flat_pages(address).await;
    check_grouped_page(address).await;
    tasks.shutdown().await;
    databases.close().await;
}

const ROUTED_LOGS: &str = r#"
INSERT INTO "LiteLLM_SpendLogs"
    (request_id, call_type, api_key, "startTime", "endTime", session_id, spend)
VALUES ('SIDE', 'acompletion', 'shared', '2026-07-14 08:00', '2026-07-14 08:01', 'trace', 1);
INSERT INTO "LiteLLM_SpendLogs"
    (request_id, call_type, api_key, "startTime", "endTime", session_id, spend)
SELECT 'older', 'acompletion', 'shared', '2026-07-14 07:00', '2026-07-14 07:01', 'trace', 2
WHERE 'SIDE' = 'replica';
"#;

#[derive(Deserialize)]
struct Summary {
    #[serde(deserialize_with = "rust_decimal::serde::arbitrary_precision::deserialize")]
    spend: Decimal,
}

async fn check_read_target(address: SocketAddr, expected: &str, count: usize, spend: Decimal) {
    let (_, logs) = get::<Vec<Log>>(address, "").await;
    assert_eq!(logs.len(), count);
    assert_eq!(logs[0].request_id, expected);
    let dates = "?start_date=2026-07-14&end_date=2026-07-15";
    let (_, daily) = get::<Vec<Summary>>(address, dates).await;
    assert_eq!(daily[0].spend, spend);
    let (_, session) = get::<Rows>(address, "/session/ui?session_id=trace").await;
    assert_eq!(session.total, count);
    assert_eq!(session.data[0].request_id, expected);
    let (_, public) = get::<Rows>(address, &format!("/v2{dates}")).await;
    assert_eq!(public.total, count);
    assert_eq!(public.data[0].request_id, expected);
    check_ui_enrichment(address, expected, count).await;
}

async fn check_ui_enrichment(address: SocketAddr, expected: &str, count: usize) {
    let ui = "/ui?start_date=2026-07-14%2000:00:00&end_date=2026-07-15%2000:00:00";
    let (_, flat) = get::<Rows>(address, ui).await;
    assert_eq!(flat.total, count);
    assert_eq!(flat.data[0].request_id, expected);
    assert_eq!(flat.data[0].session_total_count, Some(count));
    let (_, grouped) = get::<Rows>(address, &format!("{ui}&group_by_session=true")).await;
    assert_eq!(grouped.total, 1);
    assert_eq!(grouped.data[0].request_id, expected);
    assert_eq!(grouped.data[0].session_total_count, Some(count));
}

#[tokio::test]
async fn mounted_log_reads_and_enrichment_follow_replica_availability() {
    let databases = ReplicaPair::open().await;
    databases.seed(ROUTED_LOGS).await;
    let (address, mut tasks) = serve(&databases).await;
    check_read_target(address, "replica", 2, Decimal::from(3_u8)).await;
    databases.degrade();
    check_read_target(address, "writer", 1, Decimal::ONE).await;
    tasks.shutdown().await;
    databases.close().await;
}
