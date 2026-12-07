#![cfg(test)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::routing::post;
use tower::ServiceExt as _;

async fn capture(mut request: Request<Body>) -> String {
    let found = super::path_models(&mut request).await;
    let model = found.model.unwrap_or_default();
    let name = found.name.unwrap_or_default();
    format!("{model}|{name}")
}

// the path extractors LiteLLM reads as deployment "model" and "model_name"
#[tokio::test]
async fn path_models_reads_the_model_and_name_segments() {
    let application = Router::new().route("/deployment/{model}/{model_name}", post(capture));
    let response = application
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/deployment/gpt-4/primary")
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the router answers");
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    assert_eq!(text, "gpt-4|primary");
}
