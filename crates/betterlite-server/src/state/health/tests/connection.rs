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

#[rstest]
#[case::configured("aws_textract/detect-document-text", false)]
#[case::override_model("aws_textract/analyze-document", true)]
#[tokio::test]
async fn textract_signs_with_credentials_registered_after_mount(
    #[case] model: &str,
    #[case] override_model: bool,
) {
    use crate::routes::tests::{empty_config, state_for};
    use betterlite_models::decisions::Json;
    use betterlite_models::model_registration::JsonObject;
    use betterlite_router::deployment_identity::spec::DeploymentSpec;
    use std::sync::Arc;

    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"DocumentMetadata":{"Pages":1},"Blocks":[]}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = state_for(&empty_config());
    let app = mount(Router::new(), &state);
    assert!(install_router(&state, false));
    let live = state.shared.router.get().unwrap();
    let mut model_info = JsonObject::from([
        ("id".to_owned(), Json::Text("fresh".to_owned())),
        ("db_model".to_owned(), Json::Bool(true)),
        ("mode".to_owned(), Json::Text("ocr".to_owned())),
    ]);
    if override_model {
        model_info.insert(
            "health_check_model".to_owned(),
            Json::Text("aws_textract/detect-document-text".to_owned()),
        );
        model_info.insert(
            "health_check_params".to_owned(),
            Json::Object(JsonObject::from([(
                "aws_session_token".to_owned(),
                Json::Text("probe-token".to_owned()),
            )])),
        );
    }
    {
        let mut catalog = live.catalog.write().unwrap();
        Arc::make_mut(&mut catalog).push(DeploymentSpec {
            model_name: "scan".to_owned(),
            litellm_params: JsonObject::from([
                ("model".to_owned(), Json::Text(model.to_owned())),
                (
                    "api_base".to_owned(),
                    Json::Text(format!("http://{}/", upstream.address)),
                ),
                (
                    "aws_region_name".to_owned(),
                    Json::Text("us-west-2".to_owned()),
                ),
                (
                    "aws_access_key_id".to_owned(),
                    Json::Text("live-id".to_owned()),
                ),
                (
                    "aws_secret_access_key".to_owned(),
                    Json::Text("live-secret".to_owned()),
                ),
                (
                    "aws_session_token".to_owned(),
                    Json::Text("live-token".to_owned()),
                ),
            ]),
            model_info,
            extra: JsonObject::new(),
        });
    }
    let mut request = Request::get("/health?model_id=fresh")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(master_caller());
    let response = app.oneshot(request).await.unwrap();
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    assert!(text.contains("\"healthy_count\":1"), "{text}");
    assert!(!text.contains("live-secret"));
    let captured = upstream.finish().unwrap();
    assert!(captured.head.contains("Credential=live-id/"));
    assert!(captured.head.contains("Textract.DetectDocumentText"));
    let token = if override_model {
        "probe-token"
    } else {
        "live-token"
    };
    assert!(
        captured
            .head
            .to_ascii_lowercase()
            .contains(&format!("x-amz-security-token: {token}"))
    );
    assert!(!captured.body.contains("live-secret"));
}
