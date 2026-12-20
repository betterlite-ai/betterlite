#![cfg(test)]

use std::collections::BTreeMap;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::routes::router;
use crate::routes::tests::state_for;

const VANTAGE_INIT: &str = r#"{"api_key":"test-key","integration_token":"local-token"}"#;
const CLOUD_INIT: &str = r#"{"api_key":"test-key","connection_id":"local-connection"}"#;

#[rstest]
#[case::vantage_read("GET", "/vantage/settings", "")]
#[case::vantage_write("PUT", "/vantage/settings", r#"{"base_url":"http://127.0.0.1:1"}"#)]
#[case::vantage_init("POST", "/vantage/init", VANTAGE_INIT)]
#[case::vantage_preview("POST", "/vantage/dry-run", "{}")]
#[case::vantage_export("POST", "/vantage/export", "{}")]
#[case::vantage_delete("DELETE", "/vantage/delete", "")]
#[case::cloudzero_read("GET", "/cloudzero/settings", "")]
#[case::cloudzero_write("PUT", "/cloudzero/settings", r#"{"timezone":"UTC"}"#)]
#[case::cloudzero_init("POST", "/cloudzero/init", CLOUD_INIT)]
#[case::cloudzero_preview("POST", "/cloudzero/dry-run", "{}")]
#[case::cloudzero_export("POST", "/cloudzero/export", "{}")]
#[case::cloudzero_delete("DELETE", "/cloudzero/delete", "")]
#[tokio::test]
async fn mount_authenticated_routes(#[case] method: &str, #[case] path: &str, #[case] body: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-admin}")
    .unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let request = || {
        Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
    };
    let denied = app
        .clone()
        .oneshot(request().body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let authorized = request()
        .header("authorization", "Bearer sk-admin")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.oneshot(authorized).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.headers()["content-type"], "application/json");
}

#[rstest]
#[case::version("/v1/vantage/export")]
#[case::openai("/openai/v1/cloudzero/export")]
#[case::provider("/custom/v1/vantage/dry-run")]
#[case::extra("/cloudzero/extra")]
#[tokio::test]
async fn mount_rejects_aliases(#[case] path: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-admin}")
    .unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let request = Request::post(path)
        .header("authorization", "Bearer sk-admin")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}
