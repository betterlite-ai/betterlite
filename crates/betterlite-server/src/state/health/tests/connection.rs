#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use rstest::rstest;
use tower::ServiceExt as _;

use crate::app::health::mount;
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::CatalogDatabase;

#[tokio::test]
async fn mounted_connection_test_authorizes_before_using_deployment_credentials() {
    let response = reply(
        "200 OK",
        &[
            ("content-type", "application/json"),
            ("x-ms-region", "test-region"),
        ],
        r#"{"id":"chatcmpl-health","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
    );
    let upstream = serve(response, Duration::ZERO).unwrap();
    let yaml = format!(
        "model_list:\n  - model_name: connection-model\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{}/v1\n      api_key: health-provider-key\n    model_info:\n      id: connection-deployment\n",
        upstream.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    let database = CatalogDatabase::open(2).await;
    let state = database.state(&config);
    assert!(install_router(&state, false));
    let app = mount(Router::new(), &state);
    let request = || {
        Request::post("/health/test_connection")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"mode":"chat","model_info":{"id":"connection-deployment"}}"#,
            ))
            .unwrap()
    };
    let mut denied = request();
    denied.extensions_mut().insert(caller_through_key_stage(
        r#"{"user_id":"viewer","user_role":"internal_user_viewer"}"#,
    ));
    let refusal = app.clone().oneshot(denied).await.unwrap();
    assert_eq!(refusal.status(), StatusCode::FORBIDDEN);
    let refusal_body = to_bytes(refusal.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&refusal_body)
            .unwrap()
            .contains("View-only")
    );

    let mut allowed = request();
    allowed.extensions_mut().insert(master_caller());
    let accepted = app.oneshot(allowed).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let body = to_bytes(accepted.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("\"status\":\"success\"")
    );
    let captured = upstream.finish().unwrap();
    assert_eq!(captured.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(captured.body.contains("test from litellm"));
    drop(state);
    database.close().await;
}

#[rstest]
#[case::health(false)]
#[case::connection(true)]
#[tokio::test]
async fn ocr_uses_the_selected_deployment_and_reads_provider_headers(#[case] connection: bool) {
    let upstream = serve(
        reply(
            "200 OK",
            &[
                ("content-type", "application/json"),
                ("x-ms-region", "test-west"),
            ],
            r#"{"pages":[{"index":0,"markdown":"ready"}]}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let yaml = format!(
        "model_list:\n  - model_name: scan\n    litellm_params: {{model: azure_ai/mistral-ocr-2505, api_base: http://{0}, azure_ad_token: first-token}}\n    model_info: {{id: first}}\n  - model_name: scan\n    litellm_params: {{model: azure_ai/mistral-ocr-2505, api_base: http://{0}, azure_ad_token: second-token}}\n    model_info: {{id: second}}\n",
        upstream.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    let database = CatalogDatabase::open(2).await;
    let state = database.state(&config);
    assert!(install_router(&state, false));
    let app = mount(Router::new(), &state);
    let mut request = if connection {
        Request::post("/health/test_connection").header("content-type","application/json")
            .body(Body::from(r#"{"mode":"ocr","model_info":{"id":"second"},"litellm_params":{"slot":0,"deployment_id":"first"}}"#)).unwrap()
    } else {
        Request::get("/health?model_id=second")
            .body(Body::empty())
            .unwrap()
    };
    request.extensions_mut().insert(master_caller());
    let response = app.oneshot(request).await.unwrap();
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    assert!(text.contains("test-west"), "{text}");
    let captured = upstream.finish().unwrap();
    assert!(
        captured
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer second-token")
    );
    assert!(!captured.body.contains("second-token"));
    drop(state);
    database.close().await;
}
