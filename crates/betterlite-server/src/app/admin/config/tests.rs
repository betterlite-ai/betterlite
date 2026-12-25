#![cfg(test)]

use std::collections::BTreeMap;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::mount_config;
use crate::admin_settings_views::{ALERTING_SETTINGS_PATH, MODEL_SETTINGS_PATH};
use crate::auth::route_match::admit;
use crate::routes;
use crate::routes::tests::{empty_config, state_for};

const MASTER_KEY: &str = "sk-config-master";
const MASTER: &str = "general_settings:\n  master_key: sk-config-master\n";

#[derive(Deserialize)]
struct ProviderName {
    name: String,
}

#[derive(Deserialize)]
struct ErrorDetail {
    detail: ErrorText,
}

#[derive(Deserialize)]
struct ErrorText {
    error: String,
}

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

async fn call(app: &Router, path: &str, key: Option<&str>) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder().method("GET").uri(path);
    if let Some(secret) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {secret}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, body.to_vec())
}

fn booted() -> Router {
    routes::tests::router(state_for(&config(MASTER)), Router::new(), Router::new())
}

#[rstest]
#[case::model_settings(MODEL_SETTINGS_PATH)]
#[case::alerting_settings(ALERTING_SETTINGS_PATH)]
#[tokio::test]
async fn oneshot_every_path_is_mounted_and_admitted(#[case] path: &str) {
    let state = state_for(&empty_config());
    let app = mount_config(Router::new(), &state);
    let (status, _body) = call(&app, path, None).await;
    assert_ne!(status, StatusCode::NOT_FOUND, "{path}");
    assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
    assert!(admit(path, "GET").is_ok(), "{path}");
}

#[rstest]
#[case::model_settings(MODEL_SETTINGS_PATH)]
#[case::alerting_settings(ALERTING_SETTINGS_PATH)]
#[tokio::test]
async fn oneshot_the_booted_proxy_asks_for_a_key(#[case] path: &str) {
    let (status, _body) = call(&booted(), path, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
}

#[tokio::test]
async fn oneshot_the_booted_proxy_lists_the_provider_settings() {
    let (status, body) = call(&booted(), MODEL_SETTINGS_PATH, Some(MASTER_KEY)).await;
    assert_eq!(status, StatusCode::OK);
    let providers: Vec<ProviderName> = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        providers.first().map(|provider| provider.name.as_str()),
        Some("openai")
    );
}

#[tokio::test]
async fn oneshot_alerting_settings_without_a_database_answers_db_not_connected() {
    let (status, body) = call(&booted(), ALERTING_SETTINGS_PATH, Some(MASTER_KEY)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let reply: ErrorDetail = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        reply.detail.error,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}
