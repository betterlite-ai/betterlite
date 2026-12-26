#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::mount_config;
use crate::admin_settings_views::{ALERTING_SETTINGS_PATH, MODEL_SETTINGS_PATH};
use crate::app::spend::cli_writer_store;
use crate::auth::route_match::admit;
use crate::routes;
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::state::auth_key_lookup::tests::database;

const MASTER_KEY: &str = "sk-config-master";
const MASTER: &str = "general_settings:\n  master_key: sk-config-master\n";
const PLUGIN_UPDATE: &str = r#"{"field_name": "plugins", "field_value": [{"name": "docs", "url": "http://plugin.test"}], "config_type": "general_settings"}"#;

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

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct ListedPlugin {
    name: String,
    display_name: String,
    url: String,
}

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

async fn send(
    app: &Router,
    method: Method,
    path: &str,
    key: Option<&str>,
    payload: &'static str,
) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(secret) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {secret}"));
    }
    if !payload.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(payload)).unwrap())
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
#[case::model_settings(Method::GET, MODEL_SETTINGS_PATH)]
#[case::alerting_settings(Method::GET, ALERTING_SETTINGS_PATH)]
#[case::config_update(Method::POST, "/config/update")]
#[case::field_update(Method::POST, "/config/field/update")]
#[case::field_info(Method::GET, "/config/field/info?field_name=max_parallel_requests")]
#[case::config_list(Method::GET, "/config/list?config_type=general_settings")]
#[case::field_delete(Method::POST, "/config/field/delete")]
#[case::plugin_list(Method::GET, "/api/plugins")]
#[case::plugin_token(Method::GET, "/api/plugins/auth-token")]
#[case::plugin_proxy(Method::POST, "/plugin-proxy/docs/health")]
#[case::plugin_proxy_root(Method::HEAD, "/plugin-proxy/docs/")]
#[tokio::test]
async fn oneshot_every_path_is_mounted_and_admitted(#[case] method: Method, #[case] path: &str) {
    let state = state_for(&empty_config());
    let app = mount_config(Router::new(), &state);
    let route = path.split('?').next().unwrap();
    assert!(admit(route, method.as_str()).is_ok(), "{path}");
    let (status, _body) = send(&app, method, path, None, "").await;
    assert_ne!(status, StatusCode::NOT_FOUND, "{path}");
    assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
}

#[rstest]
#[case::model_settings(Method::GET, MODEL_SETTINGS_PATH)]
#[case::alerting_settings(Method::GET, ALERTING_SETTINGS_PATH)]
#[case::config_update(Method::POST, "/config/update")]
#[case::field_info(Method::GET, "/config/field/info?field_name=max_parallel_requests")]
#[case::plugin_list(Method::GET, "/api/plugins")]
#[tokio::test]
async fn oneshot_the_booted_proxy_asks_for_a_key(#[case] method: Method, #[case] path: &str) {
    let (status, _body) = send(&booted(), method, path, None, "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
}

#[tokio::test]
async fn oneshot_the_booted_proxy_lists_the_provider_settings() {
    let (status, body) = send(
        &booted(),
        Method::GET,
        MODEL_SETTINGS_PATH,
        Some(MASTER_KEY),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let providers: Vec<ProviderName> = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        providers.first().map(|provider| provider.name.as_str()),
        Some("openai")
    );
}

#[rstest]
#[case::alerting_settings(Method::GET, ALERTING_SETTINGS_PATH)]
#[case::field_info(Method::GET, "/config/field/info?field_name=max_parallel_requests")]
#[case::config_list(Method::GET, "/config/list?config_type=general_settings")]
#[tokio::test]
async fn oneshot_without_a_database_the_admin_reads_db_not_connected(
    #[case] method: Method,
    #[case] path: &str,
) {
    let (status, body) = send(&booted(), method, path, Some(MASTER_KEY), "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    let reply: ErrorDetail = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        reply.detail.error,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

// the field update re-registers the PluginRegistry in Shared, so the next /api/plugins call lists what it saved
#[tokio::test]
async fn oneshot_a_plugin_saved_through_the_field_update_is_listed() {
    let fixture = database().await;
    let loaded = config(&format!(
        "{MASTER}  database_url: {}\n",
        fixture.options.url.expose_secret()
    ));
    let store = cli_writer_store(&state_for(&loaded)).expect("the writer store builds");
    let state = state_over(&loaded, Some(RoutedStores::writer_only(Arc::clone(&store))));
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let path = "/config/field/update";
    let (saved, _row) = send(&app, Method::POST, path, Some(MASTER_KEY), PLUGIN_UPDATE).await;
    assert_eq!(saved, StatusCode::OK);
    let (status, body) = send(&app, Method::GET, "/api/plugins", Some(MASTER_KEY), "").await;
    assert_eq!(status, StatusCode::OK);
    let listed: Vec<ListedPlugin> = serde_json::from_slice(&body).unwrap();
    let expected = ListedPlugin {
        name: "docs".to_owned(),
        display_name: "docs".to_owned(),
        url: "http://plugin.test".to_owned(),
    };
    assert_eq!(listed, [expected]);
    drop(app);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}
