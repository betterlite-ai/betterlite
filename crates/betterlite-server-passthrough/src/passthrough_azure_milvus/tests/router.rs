use std::sync::Arc;

use axum::http::StatusCode;
use rstest::rstest;

use super::support::{
    FakeRegistry, Fakes, authenticated, error_message, milvus_store, request, send,
};

#[rstest]
#[case::get_azure("GET", "/azure/v1/models", Some("azure"))]
#[case::post_azure("POST", "/azure/v1/models", Some("azure"))]
#[case::put_azure("PUT", "/azure/v1/models", Some("azure"))]
#[case::delete_azure("DELETE", "/azure/v1/models", Some("azure"))]
#[case::patch_azure("PATCH", "/azure/v1/models", Some("azure"))]
#[case::get_azure_ai("GET", "/azure_ai/v1/models", Some("azure"))]
#[case::post_azure_ai("POST", "/azure_ai/v1/models", Some("azure"))]
#[case::put_azure_ai("PUT", "/azure_ai/v1/models", Some("azure"))]
#[case::delete_azure_ai("DELETE", "/azure_ai/v1/models", Some("azure"))]
#[case::patch_azure_ai("PATCH", "/azure_ai/v1/models", Some("azure"))]
#[case::get_milvus("GET", "/milvus/v1/vector_stores", None)]
#[case::post_milvus("POST", "/milvus/v1/vector_stores", None)]
#[case::put_milvus("PUT", "/milvus/v1/vector_stores", None)]
#[case::delete_milvus("DELETE", "/milvus/v1/vector_stores", None)]
#[case::patch_milvus("PATCH", "/milvus/v1/vector_stores", None)]
#[tokio::test]
async fn serves_every_method_on_every_prefix(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] provider: Option<&str>,
) {
    let mut fakes = Fakes::new();
    fakes.registry = Arc::new(FakeRegistry::with_index("coll", milvus_store()));
    let response = send(&fakes, authenticated(method, uri)).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let routes = fakes.handler.routes();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].provider.as_deref(), provider);
}

#[tokio::test]
async fn unauthenticated_requests_are_rejected() {
    let fakes = Fakes::new();
    let response = send(&fakes, request("GET", "/azure/v1/models")).await;
    assert_eq!(
        error_message(response).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "the request was not authenticated".to_owned()
        )
    );
}

#[tokio::test]
async fn unregistered_prefixes_are_not_served() {
    let fakes = Fakes::new();
    let response = send(&fakes, authenticated("GET", "/openai/v1/models")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
