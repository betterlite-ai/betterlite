use std::sync::Arc;

use axum::http::StatusCode;
use indexmap::IndexMap;
use rstest::rstest;

use super::support::{
    FakeBody, FakeProvider, FakeRegistry, Fakes, body_request, error_message, json, milvus_store,
    send,
};
use crate::passthrough_azure_milvus::ProviderError;

fn ready() -> Fakes {
    let mut fakes = Fakes::new();
    fakes.registry = Arc::new(FakeRegistry::with_index("coll", milvus_store()));
    fakes
}

#[tokio::test]
async fn rewrites_the_collection_and_relays_with_the_provider_settings() {
    let mut fakes = ready();
    fakes.body = Arc::new(FakeBody::new(json(
        r#"{"collectionName":"coll","limit":3}"#,
    )));
    let response = send(
        &fakes,
        body_request(
            "POST",
            "/milvus/v1/vector_stores/coll/query",
            Some("application/json"),
            r#"{"collectionName":"coll","limit":3}"#,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let routes = fakes.handler.routes();
    assert_eq!(routes[0].endpoint, "v1/vector_stores/coll/query");
    assert_eq!(
        routes[0].target,
        "https://milvus.test/v1/vector_stores/coll/query"
    );
    assert_eq!(routes[0].provider, None);
    assert!(!routes[0].streaming);
    assert_eq!(
        routes[0].headers,
        vec![("authorization".to_owned(), "Bearer milvus-key".to_owned())]
    );
    let rewritten = json(r#"{"collectionName":"coll-physical","limit":3}"#);
    assert_eq!(routes[0].body, Some(rewritten.clone()));
    assert_eq!(fakes.body.stored(), vec![rewritten]);
    assert_eq!(
        fakes.access.calls(),
        vec![
            "index:Milvus:coll".to_owned(),
            "store:milvus-store".to_owned()
        ]
    );
}

#[rstest]
#[case::auth("auth", "milvus credentials are missing")]
#[case::url("url", "milvus base is missing")]
#[case::target("target", "milvus target is invalid")]
#[tokio::test]
async fn provider_failures_are_internal(#[case] stage: &str, #[case] message: &str) {
    let mut fakes = ready();
    let error = ProviderError {
        message: message.to_owned(),
    };
    let provider = match stage {
        "auth" => FakeProvider {
            milvus_headers: Err(error),
            // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
            ..FakeProvider::default()
        },
        "url" => FakeProvider {
            milvus_base: Err(error),
            // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
            ..FakeProvider::default()
        },
        _ => FakeProvider {
            target_error: Some(error),
            // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
            ..FakeProvider::default()
        },
    };
    fakes.provider = Arc::new(provider);
    let response = send(
        &fakes,
        body_request(
            "POST",
            "/milvus/v1/vector_stores",
            Some("application/json"),
            r#"{"collectionName":"coll"}"#,
        ),
    )
    .await;
    assert_eq!(
        error_message(response).await,
        (StatusCode::INTERNAL_SERVER_ERROR, message.to_owned())
    );
}

#[tokio::test]
async fn an_invalid_header_name_is_internal() {
    let mut fakes = ready();
    fakes.provider = Arc::new(FakeProvider {
        milvus_headers: Ok(IndexMap::from([("bad header".to_owned(), "x".to_owned())])),
        // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
        ..FakeProvider::default()
    });
    let response = send(
        &fakes,
        body_request(
            "POST",
            "/milvus/v1/vector_stores",
            Some("application/json"),
            r#"{"collectionName":"coll"}"#,
        ),
    )
    .await;
    assert_eq!(
        error_message(response).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "the header name bad header is not valid".to_owned()
        )
    );
}
