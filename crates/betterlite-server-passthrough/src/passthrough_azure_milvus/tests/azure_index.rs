use std::sync::Arc;

use axum::http::StatusCode;
use rstest::rstest;

use super::support::{FakeAccess, Fakes, authenticated, detail_message, send};
use crate::passthrough_azure_milvus::AccessError;
use crate::passthrough_azure_milvus::azure::{azure_index_from_endpoint, is_azure_index_create};

const ADMIN_REFUSED: &str =
    "Only proxy admins can create vector store indexes. Contact your LiteLLM administrator.";

#[rstest]
#[case::bare("POST", "indexes", true)]
#[case::leading_slash("POST", "/indexes/", true)]
#[case::nested("POST", "v1/vector_stores/indexes", true)]
#[case::query("POST", "v1/vector_stores/indexes?api-version=1", true)]
#[case::get("GET", "indexes", false)]
#[case::child("POST", "v1/vector_stores/indexes/idx1", false)]
#[case::other("POST", "v1/vector_stores", false)]
#[case::suffix("POST", "notindexes", false)]
fn identifies_index_create_requests(
    #[case] method: &str,
    #[case] endpoint: &str,
    #[case] expected: bool,
) {
    assert_eq!(is_azure_index_create(method, endpoint), expected);
}

#[rstest]
#[case::simple("indexes/idx1", Some("idx1"))]
#[case::query("v1/vector_stores/indexes/idx1?api-version=1", Some("idx1"))]
#[case::trailing("indexes/", None)]
#[case::absent("v1/vector_stores", None)]
#[case::empty("v1/indexes//x", None)]
fn finds_the_index_after_the_indexes_segment(
    #[case] endpoint: &str,
    #[case] expected: Option<&str>,
) {
    assert_eq!(azure_index_from_endpoint(endpoint), expected);
}

#[rstest]
#[case::bare("/azure/indexes")]
#[case::nested("/azure/v1/vector_stores/indexes")]
#[tokio::test]
async fn a_non_admin_index_create_is_refused(#[case] uri: &str) {
    let access = FakeAccess {
        admin_error: Some(AccessError {
            status: 403,
            detail: ADMIN_REFUSED.to_owned(),
        }),
        // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
        ..FakeAccess::default()
    };
    let mut fakes = Fakes::new();
    fakes.access = Arc::new(access);
    let response = send(&fakes, authenticated("POST", uri)).await;
    assert_eq!(
        detail_message(response).await,
        (StatusCode::FORBIDDEN, ADMIN_REFUSED.to_owned())
    );
    assert_eq!(fakes.access.calls(), vec!["admin".to_owned()]);
    assert_eq!(fakes.body.reads(), 0);
    assert!(fakes.handler.routes().is_empty());
}

#[tokio::test]
async fn an_admin_index_create_goes_on_to_the_fallthrough() {
    let fakes = Fakes::new();
    let response = send(&fakes, authenticated("POST", "/azure/indexes")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(fakes.access.calls(), vec!["admin".to_owned()]);
    assert_eq!(fakes.handler.routes()[0].provider.as_deref(), Some("azure"));
}

#[tokio::test]
async fn other_requests_skip_the_admin_check() {
    let access = FakeAccess {
        admin_error: Some(AccessError {
            status: 403,
            detail: ADMIN_REFUSED.to_owned(),
        }),
        // ast-grep-ignore: no-default-struct-update - the fake overrides only the fields the test sets
        ..FakeAccess::default()
    };
    let mut fakes = Fakes::new();
    fakes.access = Arc::new(access);
    let response = send(&fakes, authenticated("GET", "/azure/indexes")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(fakes.access.calls().is_empty());
}
