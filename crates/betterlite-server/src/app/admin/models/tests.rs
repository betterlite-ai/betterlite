#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_openapi::docs_settings::DocsUrls;
use betterlite_server_management::model_insights_routes::{
    MODEL_INSIGHT_TASKS_PATH, MODEL_INSIGHTS_PATH,
};
use betterlite_server_ops::reload_routes::{
    BETA_HEADERS_RELOAD_PATH, BETA_HEADERS_SCHEDULE_PATH, BETA_HEADERS_STATUS_PATH,
    COST_MAP_RELOAD_PATH, COST_MAP_SCHEDULE_PATH, COST_MAP_SOURCE_PATH, COST_MAP_STATUS_PATH,
};
use betterlite_server_ops::root_routes::{ADAPTIVE_ROUTER_STATE_PATH, HOME_PATH};
use betterlite_server_spend::model_metrics_routes::{
    EXCEPTIONS_PATH, METRICS_PATH, SLOW_RESPONSES_PATH, STREAMING_METRICS_PATH,
};
use rstest::rstest;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

use super::mount_models;
use crate::auth::route_match::admit;
use crate::routes;
use crate::routes::tests::{empty_config, state_for};
use crate::routing::strategy_registration;

const MASTER_KEY: &str = "sk-models-master";
const MASTER: &str = "general_settings:\n  master_key: sk-models-master\n";
const ADAPTIVE: &str = "
  - model_name: smart-router
    litellm_params:
      model: auto_router/adaptive_router
      adaptive_router_config:
        available_models: [fast, strong]
  - model_name: fast
    litellm_params:
      model: openai/gpt-4o-mini
  - model_name: strong
    litellm_params:
      model: openai/gpt-4o
";
const DOCS_ENVIRONMENT: [(&str, Option<&str>); 7] = [
    ("DOCS_URL", None),
    ("REDOC_URL", None),
    ("OPENAPI_URL", None),
    ("NO_DOCS", None),
    ("NO_REDOC", None),
    ("NO_OPENAPI", None),
    ("ROOT_REDIRECT_URL", None),
];

struct Reply {
    status: StatusCode,
    content_type: Option<String>,
    body: Vec<u8>,
}

impl Reply {
    fn read<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).unwrap()
    }
}

#[derive(Deserialize)]
struct Detail {
    detail: String,
}

#[derive(Deserialize)]
struct ErrorDetail {
    detail: ErrorText,
}

#[derive(Deserialize)]
struct ErrorText {
    error: String,
}

#[derive(Deserialize)]
struct RouterStates {
    routers: Vec<RouterState>,
}

#[derive(Deserialize)]
struct RouterState {
    router_name: String,
    available_models: Vec<String>,
}

#[derive(Deserialize)]
struct CostMapSource {
    model_count: usize,
}

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

async fn call(app: &Router, method: &str, path: &str, key: Option<&str>) -> Reply {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(secret) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {secret}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| value.to_str().unwrap().to_owned());
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        content_type,
        body: body.to_vec(),
    }
}

// the full proxy router, built while the docs environment holds the given overrides
fn booted(overrides: &[(&'static str, Option<&'static str>)]) -> Router {
    let variables: Vec<_> = DOCS_ENVIRONMENT
        .iter()
        .filter(|(name, _value)| !overrides.iter().any(|(changed, _set)| changed == name))
        .chain(overrides)
        .copied()
        .collect();
    temp_env::with_vars(variables, || {
        routes::tests::router(state_for(&config(MASTER)), Router::new(), Router::new())
    })
}

fn docs_at_root() -> DocsUrls {
    DocsUrls {
        docs_url: Some(HOME_PATH.to_owned()),
        redoc_url: None,
        openapi_url: Some("/openapi.json".to_owned()),
        root_redirect_url: None,
    }
}

#[rstest]
#[case::home("GET", HOME_PATH)]
#[case::adaptive_router_state("GET", ADAPTIVE_ROUTER_STATE_PATH)]
#[case::reload_cost_map("POST", COST_MAP_RELOAD_PATH)]
#[case::schedule_cost_map("POST", COST_MAP_SCHEDULE_PATH)]
#[case::cancel_cost_map("DELETE", COST_MAP_SCHEDULE_PATH)]
#[case::cost_map_status("GET", COST_MAP_STATUS_PATH)]
#[case::cost_map_source("GET", COST_MAP_SOURCE_PATH)]
#[case::reload_beta_headers("POST", BETA_HEADERS_RELOAD_PATH)]
#[case::schedule_beta_headers("POST", BETA_HEADERS_SCHEDULE_PATH)]
#[case::cancel_beta_headers("DELETE", BETA_HEADERS_SCHEDULE_PATH)]
#[case::beta_headers_status("GET", BETA_HEADERS_STATUS_PATH)]
#[case::streaming_metrics("GET", STREAMING_METRICS_PATH)]
#[case::metrics("GET", METRICS_PATH)]
#[case::slow_responses("GET", SLOW_RESPONSES_PATH)]
#[case::exceptions("GET", EXCEPTIONS_PATH)]
#[case::model_insights("GET", MODEL_INSIGHTS_PATH)]
#[case::model_insight_tasks("GET", MODEL_INSIGHT_TASKS_PATH)]
#[tokio::test]
async fn every_path_is_mounted_and_admitted(#[case] method: &str, #[case] path: &str) {
    let state = state_for(&empty_config());
    let app = mount_models(Router::new(), &state, &DocsUrls::default());
    let reply = call(&app, method, path, None).await;
    assert_ne!(reply.status, StatusCode::NOT_FOUND, "{method} {path}");
    assert_ne!(
        reply.status,
        StatusCode::METHOD_NOT_ALLOWED,
        "{method} {path}"
    );
    assert!(admit(path, method).is_ok(), "{method} {path}");
}

#[tokio::test]
async fn home_answers_while_the_docs_leave_the_root_free() {
    let state = state_for(&empty_config());
    let app = mount_models(Router::new(), &state, &DocsUrls::default());
    let reply = call(&app, "GET", HOME_PATH, None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.read::<String>(), "LiteLLM: RUNNING");
}

#[tokio::test]
async fn home_is_left_out_while_a_docs_route_takes_the_root() {
    let state = state_for(&empty_config());
    let app = mount_models(Router::new(), &state, &docs_at_root());
    let reply = call(&app, "GET", HOME_PATH, None).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_booted_proxy_serves_the_swagger_page_at_the_root_by_default() {
    let app = booted(&[]);
    let reply = call(&app, "GET", HOME_PATH, Some(MASTER_KEY)).await;
    assert_eq!(reply.status, StatusCode::OK);
    let content_type = reply.content_type.unwrap();
    assert!(content_type.starts_with("text/html"), "{content_type}");
}

#[rstest]
#[case::no_docs(("NO_DOCS", Some("true")))]
#[case::no_openapi(("NO_OPENAPI", Some("true")))]
#[tokio::test]
async fn the_booted_proxy_answers_home_without_a_key_when_the_docs_leave_the_root(
    #[case] override_pair: (&'static str, Option<&'static str>),
) {
    let app = booted(&[override_pair]);
    let reply = call(&app, "GET", HOME_PATH, None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.read::<String>(), "LiteLLM: RUNNING");
}

#[tokio::test]
async fn the_adaptive_router_state_needs_the_strategy_slot() {
    let state = state_for(&config(&format!("{MASTER}model_list:{ADAPTIVE}")));
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let reply = call(&app, "GET", ADAPTIVE_ROUTER_STATE_PATH, Some(MASTER_KEY)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.read::<ErrorDetail>().detail.error,
        "No adaptive_router is configured on this proxy."
    );
}

#[tokio::test]
async fn the_adaptive_router_state_reads_the_router_handle_per_request() {
    let state = state_for(&config(&format!("{MASTER}model_list:{ADAPTIVE}")));
    strategy_registration::start(&state).await.unwrap();
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let before = call(&app, "GET", ADAPTIVE_ROUTER_STATE_PATH, Some(MASTER_KEY)).await;
    assert_eq!(before.status, StatusCode::NOT_FOUND);
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
    let after = call(&app, "GET", ADAPTIVE_ROUTER_STATE_PATH, Some(MASTER_KEY)).await;
    assert_eq!(after.status, StatusCode::OK);
    let routers = after.read::<RouterStates>().routers;
    assert_eq!(routers.len(), 1);
    assert_eq!(routers[0].router_name, "smart-router");
    assert_eq!(routers[0].available_models, ["fast", "strong"]);
}

#[tokio::test]
async fn the_cost_map_source_counts_the_shared_cost_map() {
    let state = state_for(&config(MASTER));
    let expected = state
        .shared
        .model_sync
        .cost_map
        .current
        .load()
        .catalog
        .adopted_size;
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let reply = call(&app, "GET", COST_MAP_SOURCE_PATH, Some(MASTER_KEY)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.read::<CostMapSource>().model_count, expected);
}

#[rstest]
#[case::model_insights(MODEL_INSIGHTS_PATH)]
#[case::model_insight_tasks(MODEL_INSIGHT_TASKS_PATH)]
#[tokio::test]
async fn the_booted_proxy_answers_the_model_insights_without_a_database(#[case] path: &str) {
    let app = booted(&[]);
    let missing_key = call(&app, "GET", path, None).await;
    assert_eq!(missing_key.status, StatusCode::UNAUTHORIZED);
    let reply = call(&app, "GET", path, Some(MASTER_KEY)).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.read::<Detail>().detail,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
    assert_eq!(reply.content_type.as_deref(), Some("application/json"));
    let bad_metric = call(
        &app,
        "GET",
        &format!("{path}?metric=latency"),
        Some(MASTER_KEY),
    )
    .await;
    assert_eq!(bad_metric.status, StatusCode::UNPROCESSABLE_ENTITY);
}
