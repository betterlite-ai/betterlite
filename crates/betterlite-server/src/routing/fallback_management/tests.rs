#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::{fs, path::PathBuf, sync::atomic::Ordering};

use super::fixtures::http::{app, provision, send};
use super::fixtures::repository::{Fixture, Rows};
use axum::{body::to_bytes, http::StatusCode, response::IntoResponse as _};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_ops::fallback_management::error::FallbackError as Failure;
use betterlite_server_ops::fallback_management::{Kind, Service};
use futures_util::FutureExt as _;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{Invalid, parse};
use crate::error_handlers::request::ValidationIssue;

const CREATE: &str = r#"{"model":"  p ","fallback_models":["b"]}"#;
#[tokio::test]
async fn fallback_management_behaviors() {
    isolation(Kind::ContentPolicy).await;
    let bad = app("router_settings: {context_window_fallbacks: [{p: [{model: b}]}]}");
    let path_window = "/fallback/p?fallback_type=context_window";
    assert_eq!(send(&bad, "GET", path_window, "").await.0, 500);
    let fixture = provision().await;
    let database = fixture.options.url.expose_secret();
    let yaml = format!("  store_model_in_db: true\n  database_url: '{database}'\n");
    let first = app(&yaml);
    let path = "/fallback/p";
    let created = send(&first, "POST", "/fallback", CREATE).await;
    assert_eq!(created.0, 200);
    assert!(created.1.contains("created successfully"));
    let restarted = app(&yaml);
    let read = send(&restarted, "GET", path, "").await;
    let expected = r#"{"model":"p","fallback_type":"general","fallback_models":["b"]}"#;
    assert_eq!(read.1, expected);
    let replaced = send(&restarted, "POST", "/fallback", CREATE).await;
    assert!(replaced.1.contains("updated successfully"));
    let deleted = send(&restarted, "DELETE", path, "").await;
    assert!(deleted.1.contains("deleted successfully"));
    assert_eq!(send(&first, "GET", path, "").await.0, 200);
    assert_eq!(send(&restarted, "GET", path, "").await.0, 404);
    assert_eq!(send(&app(&yaml), "DELETE", path, "").await.0, 404);
    drop((first, restarted));
    fixture.close_async().await.unwrap();
}
#[rstest]
#[tokio::test]
async fn fallback_management_boundaries(
    #[base_dir = "src/routing/fallback_management/fixtures/issues"]
    #[files("*.json")]
    #[mode = bytes]
    case: &[u8],
) {
    isolation(Kind::ContextWindow).await;
    let (input, expected): (String, Vec<ValidationIssue>) = serde_json::from_slice(case).unwrap();
    let response = parse(input.as_bytes()).unwrap_err().into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
    let actual: BTreeMap<String, Vec<ValidationIssue>> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(actual, BTreeMap::from([("detail".to_owned(), expected)]));
    let mut body = CREATE.as_bytes().to_vec();
    body.resize(0x0010_0000, b' ');
    let valid = parse(&body).unwrap();
    assert_eq!(valid.model, "p");
    assert_eq!(valid.fallback_type, Kind::General);
    assert_eq!(valid.fallback_models, ["b"]);
    body.push(b' ');
    assert!(matches!(parse(&body), Err(Invalid::TooLarge)));
    body[0] = b'!';
    assert!(matches!(parse(&body), Err(Invalid::TooLarge)));
}
#[rstest]
#[case::primary(r#"{"model":"x","fallback_models":["x"]}"#, 404, "not found in router")]
#[case::target(r#"{"model":"p","fallback_models":["p","x"]}"#, 400, "['x']")]
#[case::same(r#"{"model":"p","fallback_models":["p"]}"#, 400, "own fallback")]
#[case::disabled(CREATE, 400, "Database storage not enabled")]
#[tokio::test]
async fn fallback_management_errors(
    #[case] body: &'static str,
    #[case] status: u16,
    #[case] message: &str,
) {
    let (actual, detail) = send(&app(""), "POST", "/fallback", body).await;
    assert_eq!(actual, status);
    assert!(detail.starts_with(r#"{"detail":{"error":""#));
    assert!(detail.contains(message), "{detail}");
}
async fn isolation(kind: Kind) {
    let raw =
        r#"{"max_fallbacks":7,"num_retries":9,"fallbacks":[{"a":["b"]},{"a":["c"]},{"*":["d"]}]}"#;
    let yaml = include_str!("fixtures/settings.yaml");
    let fixture = Fixture::load(yaml, Some(serde_json::from_str(raw).unwrap())).unwrap();
    let rows = &fixture.rows;
    let models = ["a", "b", "c"].map(String::from);
    let service = fixture.service(Some(BTreeSet::from(models)));
    check_edits(&service, rows, kind).await;
    let absent = fixture.service(None).get("a", kind).await;
    assert!(matches!(absent, Err(Failure::NoRouter)));
    drop(rows.row.send_replace(Some(JsonData::Null)));
    let unavailable = fixture.service(Some(BTreeSet::new()));
    let restored = unavailable.get("a", Kind::General).await.unwrap();
    assert_eq!(restored.fallback_models.unwrap(), ["b"]);
}
async fn check_edits(service: &Service, rows: &Rows, kind: Kind) {
    let general = Kind::General;
    let get = |category| service.get("a", category);
    let change = |category, targets| service.change("a", category, targets);
    assert_eq!(get(general).await.unwrap().fallback_models.unwrap(), ["b"]);
    let both = Some(vec!["c".to_owned(), "b".to_owned()]);
    change(kind, Some(vec!["c".to_owned()])).await.unwrap();
    change(general, both).await.unwrap();
    check_stored(rows);
    interrupted_delete(service, rows).await;
    change(general, None).await.unwrap();
    check_stored(rows);
    assert_eq!(get(general).await.unwrap().fallback_models.unwrap(), ["d"]);
    assert_eq!(get(kind).await.unwrap().fallback_models.unwrap(), ["c"]);
}
fn check_stored(rows: &Rows) {
    let stored = serde_json::to_string(&*rows.row.borrow()).unwrap();
    assert!(stored.contains(r#""max_fallbacks":2"#));
    assert!(stored.contains(r#""default_fallbacks":["b"]"#));
    assert!(stored.contains(r#""enable_tag_filtering":false"#));
    assert!(stored.contains(r#""tag_filtering_match_any":true"#));
    assert!(stored.contains(r#""retry_after":0"#));
    assert!(stored.contains(r#""num_retries":9"#));
}
async fn interrupted_delete(service: &Service, rows: &Rows) {
    let delete = || service.change("a", Kind::General, None);
    let stored = serde_json::to_string(&*rows.row.borrow()).unwrap();
    assert!(stored.contains(r#""fallbacks":[{"a":["c","b"]},{"a":["c"]},{"*":["d"]}]"#));
    assert!(delete().now_or_never().is_none());
    rows.fail.store(true, Ordering::SeqCst);
    assert!(matches!(delete().await, Err(Failure::Storage(_))));
    assert_eq!(serde_json::to_string(&*rows.row.borrow()).unwrap(), stored);
    let live = service.get("a", Kind::General).await.unwrap();
    assert_eq!(live.fallback_models.unwrap(), ["c", "b"]);
    rows.fail.store(false, Ordering::SeqCst);
}
#[rstest]
fn replays_the_fallback_corpus(#[files("fuzz/corpus/fallback/*")] path: PathBuf) {
    let parsed = parse(&fs::read(&path).unwrap());
    if path.ends_with("fallback-management-valid.json") {
        assert_eq!(parsed.as_ref().unwrap().fallback_type, Kind::ContextWindow);
    }
    if path.ends_with("fallback-management-invalid.json") {
        assert!(matches!(parsed, Err(Invalid::Fields(_))));
    }
}
