#![cfg(test)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fs, pin::pin};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_repository::config::ConfigError;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_ops::fallback_management::error::FallbackError as Failure;
use betterlite_server_ops::fallback_management::{Kind, Repository, Service};
use clap::Parser;
use futures_util::poll;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::watch;
use tower::ServiceExt as _;

use super::{Invalid, parse};
use crate::router_settings::view::settings_store;
use crate::routes::router;
use crate::routes::tests::{empty_config, state_for};

const CREATE: &str = r#"{"model":"  p ","fallback_models":["b"]}"#;
const CONFIG: &str = "model_list:
  - {model_name: p, litellm_params: {model: openai/gpt-4}}
  - {model_name: b, litellm_params: {model: openai/gpt-4o}}
general_settings:
  master_key: sk-test
";
#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn app(extra: &str) -> Router {
    let lookup = BTreeMap::<String, String>::new();
    let yaml = format!("{CONFIG}{extra}");
    let config = ConfigLoader { lookup }.load(&yaml).unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    router(state_for(&config), shutdown, Router::new(), Router::new())
}

async fn send(app: &Router, method: &str, path: &str, body: &'static str) -> (u16, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}
#[tokio::test]
async fn fallback_management_behaviors() {
    isolation(Kind::ContentPolicy).await;
    let bad = app("router_settings: {context_window_fallbacks: [{p: [{model: b}]}]}");
    let path_window = "/fallback/p?fallback_type=context_window";
    assert_eq!(send(&bad, "GET", path_window, "").await.0, 500);
    let environment = Environment::parse_from(["test"]);
    let url = environment.url.map(SecretString::from);
    let schema = pinned_schema::statements().await.unwrap();
    let task = PostgresFixture::provision_with_statements(url.as_ref(), schema);
    let fixture = task.resolve().await.unwrap();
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
#[case::blank(r#"{"model":" ","fallback_models":["b"]}"#, "model")]
#[case::empty(r#"{"model":"a","fallback_models":[]}"#, "fallback_models")]
#[case::duplicate(r#"{"model":"a","fallback_models":["b","c","b"]}"#, "fallback_models")]
#[case::category(
    r#"{"model":"a","fallback_models":["b"],"fallback_type":"other"}"#,
    "fallback_type"
)]
#[case::malformed("{", "body")]
#[case::trailing(r#"{"model":"a","fallback_models":["b"]}!"#, "body")]
#[case::wrong_model(r#"{"model":3,"fallback_models":["b"]}"#, "model")]
#[case::wrong_list(r#"{"model":"a","fallback_models":3}"#, "fallback_models")]
#[tokio::test]
async fn fallback_management_boundaries(#[case] input: &str, #[case] field: &str) {
    isolation(Kind::ContextWindow).await;
    let error = parse(input.as_bytes()).unwrap_err();
    assert!(error.to_string().contains(field));
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert!(String::from_utf8(bytes.to_vec()).unwrap().contains(field));
    let mut body = CREATE.as_bytes().to_vec();
    body.resize(1_048_576, b' ');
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
struct Rows {
    row: watch::Sender<JsonData>,
    fail: AtomicBool,
}
#[async_trait]
impl Repository for Rows {
    async fn read(&self) -> Result<Option<JsonData>, ConfigError> {
        Ok(Some(self.row.borrow().clone()))
    }
    async fn write(&self, data: JsonData) -> Result<(), ConfigError> {
        tokio::task::yield_now().await;
        if self.fail.load(Ordering::SeqCst) {
            return Err(ConfigError::Database(DbError::NoDbConnected));
        }
        drop(self.row.send_replace(data));
        Ok(())
    }
}
async fn isolation(kind: Kind) {
    let raw = r#"{"num_retries":9,"fallbacks":[{"a":["b"]},{"a":["c"]},{"*":["d"]}]}"#;
    let row = watch::channel(serde_json::from_str(raw).unwrap()).0;
    let rows = Arc::new(Rows {
        row,
        fail: AtomicBool::new(false),
    });
    let config = empty_config();
    let store: Arc<dyn Repository> = Arc::<Rows>::clone(&rows);
    let mut service = Service::new(&config, settings_store(&config), Some(Arc::clone(&store)));
    service.models = Some(["a", "b", "c"].map(String::from).into_iter().collect());
    let general = Kind::General;
    let get = |category| service.get("a", category);
    let change = |category, targets| service.change("a", category, targets);
    assert_eq!(get(general).await.unwrap().fallback_models.unwrap(), ["b"]);
    let both = Some(vec!["c".to_owned(), "b".to_owned()]);
    change(kind, Some(vec!["c".to_owned()])).await.unwrap();
    change(general, both).await.unwrap();
    let stored = serde_json::to_string(&*rows.row.borrow()).unwrap();
    assert!(stored.contains(r#""fallbacks":[{"a":["c","b"]},{"a":["c"]},{"*":["d"]}]"#));
    assert!(stored.contains(r#""num_retries":9"#));
    {
        let mut pinned = pin!(change(general, None));
        assert!(poll!(&mut pinned).is_pending());
    }
    rows.fail.store(true, Ordering::SeqCst);
    let failure = change(general, None).await;
    assert!(matches!(failure, Err(Failure::Storage(_))));
    assert_eq!(serde_json::to_string(&*rows.row.borrow()).unwrap(), stored);
    let live = get(general).await.unwrap();
    assert_eq!(live.fallback_models.unwrap(), ["c", "b"]);
    rows.fail.store(false, Ordering::SeqCst);
    change(general, None).await.unwrap();
    assert_eq!(get(general).await.unwrap().fallback_models.unwrap(), ["d"]);
    assert_eq!(get(kind).await.unwrap().fallback_models.unwrap(), ["c"]);
    service.models = None;
    let absent = service.get("a", kind).await;
    assert!(matches!(absent, Err(Failure::NoRouter)));
    drop(rows.row.send_replace(JsonData::Null));
    let unavailable = Service::new(&config, settings_store(&config), Some(store));
    let missing = unavailable.get("a", general).await;
    assert!(matches!(missing, Err(Failure::Missing(..))));
}
#[rstest]
fn replays_the_fallback_corpus(#[files("fuzz/corpus/fallback/*")] path: PathBuf) {
    let parsed = parse(&fs::read(&path).unwrap());
    if path.ends_with("fallback-management-valid.json") {
        assert_eq!(parsed.unwrap().fallback_type, Kind::ContextWindow);
    } else if path.ends_with("fallback-management-invalid.json") {
        assert!(parsed.unwrap_err().to_string().contains("fallback_models"));
    }
}
