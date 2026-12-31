use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use rstest::rstest;

use super::{MASTER_KEY, answered, keyed_state};
use crate::app::pass_through::routes::vertex_azure::provider_route;
use crate::routes::tests::router;

const VERTEX: &str = "No Vertex AI location";
const AZURE: &str = "make pass-through calls to Azure";

#[rstest]
#[case::batch_create("POST", "/vertex_ai/v1/batches", true)]
#[case::batch_list("GET", "/vertex-ai/v1/batches", true)]
#[case::batch_retrieve("GET", "/azure/v1/batches/777", true)]
#[case::batch_cancel("POST", "/azure_ai/v1/batches/777/cancel", true)]
#[case::file_upload("POST", "/azure/v1/files", true)]
#[case::file_list("GET", "/milvus/v1/files", true)]
#[case::file_content("GET", "/azure_ai/v1/files/file-1/content", true)]
#[case::file_delete("DELETE", "/azure/v1/files/file-1", true)]
#[case::batch_item_post("POST", "/vertex_ai/v1/batches/777", false)]
#[case::batch_item_put("PUT", "/vertex_ai/v1/batches/777", false)]
#[case::batch_empty_id("GET", "/vertex_ai/v1/batches/", false)]
#[case::file_empty_id("DELETE", "/azure/v1/files/", false)]
#[case::file_item_post("POST", "/azure/v1/files/file-1", false)]
#[case::collection_put("PUT", "/azure/v1/files", false)]
#[case::collection_delete("DELETE", "/vertex_ai/v1/batches", false)]
#[case::other_collection("GET", "/vertex_ai/v1/models", false)]
#[case::other_version("GET", "/vertex_ai/v2/batches", false)]
#[case::prefix_only("GET", "/azure_aiv1/batches", false)]
#[case::foreign_prefix("GET", "/openai/v1/batches", false)]
fn provider_route_keeps_litellms_batch_and_file_routes(
    #[case] method: &str,
    #[case] path: &str,
    #[case] delegated: bool,
) {
    assert_eq!(provider_route(method, path), delegated);
}

// the batch and file handlers answer their own errors, so the family's marker only shows where the catch-all ran
#[rstest]
#[case::batch_create("POST", "/vertex_ai/v1/batches", VERTEX, false)]
#[case::batch_retrieve("GET", "/vertex_ai/v1/batches/777", VERTEX, false)]
#[case::batch_cancel("POST", "/vertex_ai/v1/batches/777/cancel", VERTEX, false)]
#[case::file_upload("POST", "/azure/v1/files", AZURE, false)]
#[case::file_delete("DELETE", "/azure/v1/files/file-1", AZURE, false)]
#[case::batch_item_put("PUT", "/vertex_ai/v1/batches/777", VERTEX, true)]
#[case::batch_item_post("POST", "/vertex_ai/v1/batches/777", VERTEX, true)]
#[case::collection_put("PUT", "/azure/v1/files", AZURE, true)]
#[tokio::test]
async fn the_booted_app_keeps_the_batch_and_file_routes_under_family_prefixes(
    #[case] method: &str,
    #[case] path: &str,
    #[case] marker: &str,
    #[case] family: bool,
) {
    let app = router(keyed_state(), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .header("x-goog-api-key", "oracle-b8608-google-key")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (_status, text) = answered(&app, request).await;
    assert_eq!(text.contains(marker), family, "{text}");
}
