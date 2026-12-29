use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
use axum::{Extension, Router};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_openapi::docs_settings::DocsUrls;
use betterlite_server_inference::route_inspection::Route;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde::Deserialize;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::super::{RouteCatalog, router};
use super::catalog::{assert_mcp_app, check_inventory};
use crate::auth::route_match::admit;
use crate::routes;
use crate::routes::tests::{empty_config, state_for};
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};

const MASTER: &str = "general_settings:\n  master_key: sk-directory-master\n";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Directory {
    routes: Vec<Entry>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub(super) path: String,
    pub(super) methods: Vec<String>,
    pub(super) name: Option<String>,
    pub(super) endpoint: String,
    pub(super) mounted_app: Option<bool>,
}

async fn read(app: &Router) -> Vec<Entry> {
    let request = Request::get("/routes").body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    serde_json::from_slice::<Directory>(&bytes).unwrap().routes
}

#[tokio::test]
async fn directory_includes_itself() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MASTER)
    .unwrap();
    let app = routes::tests::router(state_for(&config), Router::new(), Router::new());
    assert!(admit("/v1/routes", "GET").is_err());
    let entries = read(&app).await;
    let matching: Vec<_> = entries
        .iter()
        .filter(|entry| entry.path == "/routes")
        .collect();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0].name.as_deref(), Some("get_routes"));
    assert_eq!(matching[0].endpoint, "get_routes");
    assert_eq!(matching[0].methods, ["GET"]);
    assert!(
        !entries
            .iter()
            .any(|entry| entry.path == "/v1/routes" || entry.path == "/v1/chat/completions")
    );
    assert!(!entries.iter().any(|entry| entry.path == "/memory-usage"));
    let alias = Request::get("/v1/routes").body(Body::empty()).unwrap();
    assert_eq!(
        app.oneshot(alias).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn aliases_are_distinct() {
    let config = empty_config();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(42)).unwrap();
    let hooks = Arc::new(PythonHooks::new(None));
    let shared = shared_from_process(&config, &executor, hooks).unwrap();
    let (app, _state) = application(&config, executor, shared, &TaskTracker::new())
        .await
        .unwrap();
    let entries = read(&app).await;
    check_inventory(&entries);
    let aliases: Vec<_> = entries
        .iter()
        .filter(|entry| entry.endpoint == "chat_completion")
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(
        aliases,
        [
            "/chat/completions",
            "/v1/chat/completions",
            "/engines/{model}/chat/completions",
            "/openai/deployments/{model}/chat/completions"
        ]
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.path == "/team/{team_id}/members/me")
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.path == "/user/daily/activity/aggregated/keys")
    );
}

struct Reject;

#[async_trait]
impl CustomAuth for Reject {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        assert_eq!(request.route, "/routes");
        Err(AuthFailure::Http {
            detail: "denied by directory policy".to_owned(),
            param: None,
            status_code: 403,
            invalid_virtual_key: false,
        })
    }
}

#[rstest]
#[case::builtin(Vec::new())]
#[case::also_configured(vec!["/routes".to_owned()])]
#[tokio::test]
async fn custom_auth_still_runs(#[case] public: Vec<String>) {
    let mut config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MASTER)
    .unwrap();
    config.sections.auth_route_patterns.public_routes = public;
    let mut state = state_for(&config);
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.custom = Some(Arc::new(Reject));
    let app = routes::tests::router(state, Router::new(), Router::new());
    let request = Request::get("/routes").body(Body::empty()).unwrap();
    let denied = app.oneshot(request).await.unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
}

#[rstest]
#[case::enabled("false", StatusCode::OK)]
#[case::disabled("true", StatusCode::NOT_FOUND)]
#[tokio::test]
async fn docs_enablement_matches_catalog(#[case] disabled: &str, #[case] status: StatusCode) {
    let env = [
        ("NO_OPENAPI", Some(disabled)),
        ("OPENAPI_URL", None),
        ("DOCS_URL", Some("/guide")),
        ("ROOT_REDIRECT_URL", Some("/ui")),
        ("REDOC_URL", Some("/reference")),
    ];
    let app = temp_env::with_vars(env, || {
        routes::tests::router(state_for(&empty_config()), Router::new(), Router::new())
    });
    let entries = read(&app).await;
    let paths: Vec<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
    let enabled = status == StatusCode::OK;
    assert_eq!(paths.contains(&"/guide"), enabled);
    assert_eq!(paths.contains(&"/reference"), enabled);
    assert_eq!(paths.contains(&"/docs/oauth2-redirect"), enabled);
    assert_eq!(paths.contains(&"/openapi.json"), enabled);
    assert!(!paths.contains(&"/redoc"));
    assert!(
        entries
            .iter()
            .any(|entry| entry.path == "/" && entry.endpoint == "root_redirect")
    );
    let actual = Request::get("/guide").body(Body::empty()).unwrap();
    assert_eq!(app.oneshot(actual).await.unwrap().status(), status);
}

fn probe_app() -> Router {
    let inspect = Router::new().route(
        "/v1/chat/completions",
        post(|Extension(catalog): Extension<RouteCatalog>| async move {
            (Extension(catalog), StatusCode::OK)
        }),
    );
    let wrong_method = Router::new().route("/v1/embeddings", get(|| async { StatusCode::OK }));
    routes::tests::router(state_for(&empty_config()), inspect, wrong_method)
}

#[tokio::test]
async fn probe_checks_methods_and_paths() {
    let app = probe_app();
    let entries = read(&app).await;
    assert!(
        entries
            .iter()
            .any(|entry| entry.path == "/v1/chat/completions")
    );
    assert!(!entries.iter().any(|entry| entry.path == "/v1/embeddings"));
}

#[tokio::test]
async fn snapshot_replacement() {
    let app = probe_app();
    let before = read(&app).await;
    let request = Request::post("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"model":"chat","messages":[]}"#))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let catalog = response.extensions().get::<RouteCatalog>().unwrap();
    assert!(catalog.replace(Vec::new()).is_err());
    assert_eq!(read(&app).await, before);
    catalog
        .replace(vec![Route {
            path: Some("/updated".to_owned()),
            methods: Some(Some(vec!["PUT".to_owned()])),
            name: Some("changed".to_owned()),
            endpoint: Some("replacement".to_owned()),
            app: None,
        }])
        .unwrap();
    assert_eq!(
        read(&app).await,
        [Entry {
            path: "/updated".to_owned(),
            methods: vec!["PUT".to_owned()],
            name: Some("changed".to_owned()),
            endpoint: "replacement".to_owned(),
            mounted_app: None,
        }]
    );
}

#[tokio::test]
async fn missing_catalog_is_not_an_empty_directory() {
    let request = Request::get("/routes").body(Body::empty()).unwrap();
    let catalog = RouteCatalog::registered(&Router::new(), &DocsUrls::default());
    let app = router().layer(Extension(catalog));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn root_redirect_yields_to_swagger_and_openapi_has_priority() {
    let env = [
        ("ROOT_REDIRECT_URL", Some("/ui")),
        ("OPENAPI_URL", Some("/spec")),
        ("REDOC_URL", Some("/spec")),
        ("DOCS_URL", Some("/")),
    ];
    let app = temp_env::with_vars(env, || {
        routes::tests::router(state_for(&empty_config()), Router::new(), Router::new())
    });
    let entries = read(&app).await;
    let docs: Vec<_> = entries
        .iter()
        .filter(|entry| entry.path == "/" || entry.path == "/spec")
        .map(|entry| entry.endpoint.as_str())
        .collect();
    assert_eq!(docs, ["home", "swagger_ui_html", "openapi"]);
}

#[tokio::test]
async fn redoc_at_root_prevents_duplicate_redirect() {
    let env = [
        ("ROOT_REDIRECT_URL", Some("/ui")),
        ("OPENAPI_URL", Some("/spec")),
        ("REDOC_URL", Some("/")),
        ("DOCS_URL", Some("/guide")),
    ];
    let app = temp_env::with_vars(env, || {
        routes::tests::router(state_for(&empty_config()), Router::new(), Router::new())
    });
    let directory = read(&app).await;
    let roots: Vec<_> = directory
        .iter()
        .filter(|entry| entry.path == "/")
        .map(|entry| entry.endpoint.as_str())
        .collect();
    assert_eq!(roots, ["home", "redoc_html"]);
}

#[tokio::test]
async fn mcp_mount_has_mounted_app() {
    let plain = router();
    let absent = RouteCatalog::registered(&plain, &DocsUrls::default());
    let plain_app = plain.layer(Extension(absent));
    assert!(
        read(&plain_app)
            .await
            .iter()
            .all(|route| route.mounted_app.is_none())
    );
    let app = routes::tests::router(state_for(&empty_config()), Router::new(), Router::new());
    let entries = read(&app).await;
    let first = entries
        .iter()
        .position(|entry| entry.mounted_app == Some(true))
        .unwrap();
    assert_mcp_app(&mut entries[first..].iter());
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.mounted_app == Some(true))
            .count(),
        8
    );
    assert!(entries.iter().any(|entry| entry.path == "/mcp"
        && entry.endpoint == "aggregate_mcp_route"
        && entry.mounted_app.is_none()));
}
