use std::sync::Arc;

use axum::extract::Request;
use axum::http::StatusCode;
use rstest::rstest;

use super::support::{
    FakeAccess, FakeBody, FakeProvider, FakeRegistry, Fakes, MALFORMED_BODY_MESSAGE,
    assert_request_body_failure, authenticated, detail_message, error_message, internal_body_error,
    json, malformed_body, milvus_store, send,
};
use crate::passthrough_azure_milvus::{AccessError, VectorProvider};

const MISSING_CONFIG: &str = "Unable to find Milvus vector store config.";
const MISSING_REGISTRIES: &str =
    "Unable to find Milvus vector store index registry or vector store registry.";

fn ready() -> Fakes {
    let mut fakes = Fakes::new();
    fakes.registry = Arc::new(FakeRegistry::with_index("coll", milvus_store()));
    fakes
}

fn bare() -> Fakes {
    let registry = FakeRegistry {
        has_index_registry: true,
        has_store_registry: true,
        // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
        ..FakeRegistry::default()
    };
    let mut fakes = Fakes::new();
    fakes.registry = Arc::new(registry);
    fakes
}

fn milvus_post() -> Request {
    authenticated("POST", "/milvus/v1/vector_stores")
}

#[tokio::test]
async fn a_missing_config_is_internal_before_the_body_is_read() {
    let mut fakes = ready();
    fakes.provider = Arc::new(FakeProvider {
        configured: vec![VectorProvider::AzureAi],
        // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
        ..FakeProvider::default()
    });
    let response = send(&fakes, milvus_post()).await;
    assert_eq!(
        error_message(response).await,
        (StatusCode::INTERNAL_SERVER_ERROR, MISSING_CONFIG.to_owned())
    );
    assert_eq!(fakes.body.reads(), 0);
    assert!(fakes.handler.routes().is_empty());
}

#[rstest]
#[case::int(r#"{"collectionName":12}"#, "int")]
#[case::huge_int(r#"{"collectionName":123456789012345678901234567890}"#, "int")]
#[case::float(r#"{"collectionName":1.5}"#, "float")]
#[case::huge_float(r#"{"collectionName":1e400}"#, "float")]
#[case::bool(r#"{"collectionName":true}"#, "bool")]
#[case::list(r#"{"collectionName":["a"]}"#, "list")]
#[case::dict(r#"{"collectionName":{"a":1}}"#, "dict")]
#[tokio::test]
async fn a_non_string_collection_name_is_refused(#[case] text: &str, #[case] kind: &str) {
    let mut fakes = ready();
    fakes.body = Arc::new(FakeBody::new(json(text)));
    let response = send(&fakes, milvus_post()).await;
    let detail = format!("collectionName must be a string. Got {kind}");
    assert_eq!(
        detail_message(response).await,
        (StatusCode::BAD_REQUEST, detail)
    );
}

#[rstest]
#[case::missing(r#"{}"#)]
#[case::null(r#"{"collectionName":null}"#)]
#[case::empty(r#"{"collectionName":""}"#)]
#[case::other(r#"{"other":1}"#)]
#[tokio::test]
async fn a_missing_collection_name_is_refused(#[case] text: &str) {
    let mut fakes = ready();
    fakes.body = Arc::new(FakeBody::new(json(text)));
    let response = send(&fakes, milvus_post()).await;
    let detail = format!("Collection name is required. Got {text}");
    assert_eq!(
        detail_message(response).await,
        (StatusCode::BAD_REQUEST, detail)
    );
}

#[rstest]
#[case::no_index("no_index")]
#[case::no_store("no_store")]
#[case::neither("neither")]
#[tokio::test]
async fn missing_registries_are_internal(#[case] kind: &str) {
    let (has_index, has_store) = match kind {
        "no_index" => (false, true),
        "no_store" => (true, false),
        _ => (false, false),
    };
    let registry = FakeRegistry {
        has_index_registry: has_index,
        has_store_registry: has_store,
        // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
        ..FakeRegistry::default()
    };
    let mut fakes = Fakes::new();
    fakes.registry = Arc::new(registry);
    let response = send(&fakes, milvus_post()).await;
    assert_eq!(
        error_message(response).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            MISSING_REGISTRIES.to_owned()
        )
    );
    assert_eq!(fakes.body.reads(), 1);
}

#[rstest]
#[case::client_name(r#"{"collectionName":"coll"}"#, "coll")]
#[case::backing_name(r#"{"collectionName":"coll-physical"}"#, "coll-physical")]
#[tokio::test]
async fn an_unmanaged_collection_is_refused(#[case] text: &str, #[case] name: &str) {
    let mut fakes = bare();
    fakes.body = Arc::new(FakeBody::new(json(text)));
    let response = send(&fakes, milvus_post()).await;
    let detail = format!(
        "Collection {name} is not a litellm managed vector store index. Only litellm managed vector store indexes are supported."
    );
    assert_eq!(
        detail_message(response).await,
        (StatusCode::BAD_REQUEST, detail)
    );
    assert!(fakes.access.calls().is_empty());
}

#[tokio::test]
async fn an_index_access_refusal_is_forwarded() {
    let access = FakeAccess {
        index_error: Some(AccessError {
            status: 403,
            detail: "index denied".to_owned(),
        }),
        // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
        ..FakeAccess::default()
    };
    let mut fakes = ready();
    fakes.access = Arc::new(access);
    let response = send(&fakes, milvus_post()).await;
    assert_eq!(
        detail_message(response).await,
        (StatusCode::FORBIDDEN, "index denied".to_owned())
    );
    assert_eq!(fakes.access.calls(), vec!["index:Milvus:coll".to_owned()]);
}

#[rstest]
#[case::index("index", "Vector store index not found for coll", 0)]
#[case::store("store", "Vector store not found for milvus-store", 1)]
#[tokio::test]
async fn missing_records_are_internal(
    #[case] kind: &str,
    #[case] expected: &str,
    #[case] stored: usize,
) {
    let mut registry = FakeRegistry::with_index("coll", milvus_store());
    if kind == "index" {
        registry.indexes.clear();
    } else {
        registry.stores.clear();
    }
    let mut fakes = Fakes::new();
    fakes.registry = Arc::new(registry);
    let response = send(&fakes, milvus_post()).await;
    assert_eq!(
        error_message(response).await,
        (StatusCode::INTERNAL_SERVER_ERROR, expected.to_owned())
    );
    assert_eq!(fakes.body.stored().len(), stored);
}

#[tokio::test]
async fn a_store_access_refusal_is_forwarded_after_the_rewrite() {
    let access = FakeAccess {
        store_error: Some(AccessError {
            status: 403,
            detail: "store denied".to_owned(),
        }),
        // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
        ..FakeAccess::default()
    };
    let mut fakes = ready();
    fakes.access = Arc::new(access);
    let response = send(&fakes, milvus_post()).await;
    assert_eq!(
        detail_message(response).await,
        (StatusCode::FORBIDDEN, "store denied".to_owned())
    );
    assert_eq!(fakes.body.stored().len(), 1);
    assert_eq!(
        fakes.access.calls(),
        vec![
            "index:Milvus:coll".to_owned(),
            "store:milvus-store".to_owned()
        ]
    );
}

#[tokio::test]
async fn a_body_read_failure_is_internal() {
    let mut fakes = ready();
    fakes.body = Arc::new(FakeBody::error(internal_body_error(
        "the milvus body could not be read",
    )));
    let response = send(&fakes, milvus_post()).await;
    assert_eq!(
        error_message(response).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "the milvus body could not be read".to_owned()
        )
    );
}

#[tokio::test]
async fn a_malformed_json_body_is_a_request_body_error() {
    let mut fakes = ready();
    fakes.body = Arc::new(FakeBody::error(malformed_body(MALFORMED_BODY_MESSAGE)));
    let response = send(&fakes, milvus_post()).await;
    assert_request_body_failure(response, MALFORMED_BODY_MESSAGE).await;
}
