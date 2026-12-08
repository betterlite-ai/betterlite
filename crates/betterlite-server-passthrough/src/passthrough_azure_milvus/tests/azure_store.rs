use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use rstest::rstest;

use super::support::{
    FakeAccess, FakeProvider, FakeRegistry, FakeRouter, Fakes, authenticated, azure_store,
    detail_message, error_message, send, store,
};
use crate::passthrough_azure_milvus::{AccessError, ProviderError, VectorProvider};

fn indexed(store: ManagedVectorStore) -> Fakes {
    let mut fakes = Fakes::new();
    fakes.router = Some(Arc::new(FakeRouter::new(&["other"])));
    fakes.registry = Arc::new(FakeRegistry::with_index("idx1", store));
    fakes
}

#[tokio::test]
async fn forwards_a_managed_index_with_the_store_settings() {
    let fakes = indexed(azure_store());
    let response = send(
        &fakes,
        authenticated("POST", "/azure_ai/indexes/idx1/query"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let routes = fakes.handler.routes();
    assert_eq!(routes[0].endpoint, "indexes/idx1/query");
    assert_eq!(routes[0].target, "https://search.test/indexes/idx1/query");
    assert_eq!(routes[0].provider.as_deref(), Some("azure_ai"));
    assert!(!routes[0].streaming);
    assert_eq!(
        routes[0].headers,
        vec![("api-key".to_owned(), "search-key".to_owned())]
    );
    assert_eq!(
        fakes.access.calls(),
        vec![
            "index:AzureAi:idx1".to_owned(),
            "store:azure-store".to_owned()
        ]
    );
}

#[rstest]
#[case::provider("provider", "Provider config not found for Azure AI")]
#[case::registry("registry", "Vector store registry not found")]
#[tokio::test]
async fn missing_index_dependencies_are_internal(#[case] kind: &str, #[case] expected: &str) {
    let mut fakes = indexed(azure_store());
    if kind == "provider" {
        fakes.provider = Arc::new(FakeProvider {
            configured: vec![VectorProvider::Milvus],
            // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
            ..FakeProvider::default()
        });
    } else {
        let mut registry = FakeRegistry::with_index("idx1", azure_store());
        registry.has_store_registry = false;
        fakes.registry = Arc::new(registry);
    }
    let response = send(
        &fakes,
        authenticated("POST", "/azure_ai/indexes/idx1/query"),
    )
    .await;
    assert_eq!(
        error_message(response).await,
        (StatusCode::INTERNAL_SERVER_ERROR, expected.to_owned())
    );
}

#[rstest]
#[case::index("index", "Vector store index not found for idx1")]
#[case::store("store", "Vector store not found for azure-store")]
#[tokio::test]
async fn missing_index_records_are_internal(#[case] kind: &str, #[case] expected: &str) {
    let mut registry = FakeRegistry::with_index("idx1", azure_store());
    if kind == "index" {
        registry.indexes.clear();
    } else {
        registry.stores.clear();
    }
    let mut fakes = Fakes::new();
    fakes.router = Some(Arc::new(FakeRouter::new(&["other"])));
    fakes.registry = Arc::new(registry);
    let response = send(
        &fakes,
        authenticated("POST", "/azure_ai/indexes/idx1/query"),
    )
    .await;
    assert_eq!(
        error_message(response).await,
        (StatusCode::INTERNAL_SERVER_ERROR, expected.to_owned())
    );
}

#[rstest]
#[case::index("index")]
#[case::store("store")]
#[tokio::test]
async fn access_refusals_are_forwarded(#[case] kind: &str) {
    let error = AccessError {
        status: 403,
        detail: format!("{kind} denied"),
    };
    let access = if kind == "index" {
        FakeAccess {
            index_error: Some(error),
            // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
            ..FakeAccess::default()
        }
    } else {
        FakeAccess {
            store_error: Some(error),
            // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
            ..FakeAccess::default()
        }
    };
    let mut fakes = indexed(azure_store());
    fakes.access = Arc::new(access);
    let response = send(
        &fakes,
        authenticated("POST", "/azure_ai/indexes/idx1/query"),
    )
    .await;
    assert_eq!(
        detail_message(response).await,
        (StatusCode::FORBIDDEN, format!("{kind} denied"))
    );
    assert!(fakes.handler.routes().is_empty());
}

#[tokio::test]
async fn a_missing_api_base_is_internal() {
    let fakes = indexed(store("azure-store", r#"{"api_key":"search-key"}"#));
    let response = send(
        &fakes,
        authenticated("POST", "/azure_ai/indexes/idx1/query"),
    )
    .await;
    assert_eq!(
        error_message(response).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "API base not found for idx1".to_owned()
        )
    );
}

#[tokio::test]
async fn an_auth_header_failure_is_internal() {
    let mut fakes = indexed(azure_store());
    fakes.provider = Arc::new(FakeProvider {
        azure_headers: Err(ProviderError {
            message: "azure credentials are missing".to_owned(),
        }),
        // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
        ..FakeProvider::default()
    });
    let response = send(
        &fakes,
        authenticated("POST", "/azure_ai/indexes/idx1/query"),
    )
    .await;
    assert_eq!(
        error_message(response).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "azure credentials are missing".to_owned()
        )
    );
}
