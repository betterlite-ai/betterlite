use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request};
use axum::http::{StatusCode, Uri};
use axum::routing::{any, post};
use rstest::rstest;

use super::{MASTER_KEY, answered, bare, keyed_state, mount};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::routes::vertex_azure::native;
use crate::auth::auth_identity::AuthContext;
use crate::routes::key_auth::with_key_auth;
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
#[case::batch_empty_id("GET", "/vertex_ai/v1/batches/", true)]
#[case::file_empty_id("DELETE", "/azure/v1/files/", true)]
#[case::empty_file_update("PATCH", "/milvus/v1/files/", false)]
#[case::file_suffix("GET", "/azure/v1/files-more/abc", false)]
#[case::other_item("GET", "/milvus/v1/models/abc", false)]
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
    let matched = native::resolve(path);
    assert_eq!(
        matched.is_some_and(|route| route.methods.contains(&method)),
        delegated
    );
}

fn keyed(method: &str, path: &str) -> Request {
    let bearer = format!("Bearer {MASTER_KEY}");
    let headers = [
        ("authorization", bearer.as_str()),
        ("x-goog-api-key", "oracle-b8608-google-key"),
        ("content-type", "application/json"),
    ];
    let mut request = bare(method, path, &headers);
    *request.body_mut() = Body::from("{}");
    request
}

// the batch and file handlers answer their own errors, so the family's marker only shows where the catch-all ran
#[rstest]
#[case::batch_create("POST", "/vertex_ai/v1/batches", VERTEX, false)]
#[case::batch_retrieve("GET", "/vertex_ai/v1/batches/777", VERTEX, false)]
#[case::batch_cancel("POST", "/vertex_ai/v1/batches/777/cancel", VERTEX, false)]
#[case::encoded_cancel("POST", "/vertex_ai/v1/batches/job%2Fcancel", VERTEX, false)]
#[case::file_upload("POST", "/azure/v1/files", AZURE, false)]
#[case::file_delete("DELETE", "/azure/v1/files/file-1", AZURE, false)]
#[case::batch_item_put("PUT", "/vertex_ai/v1/batches/777", VERTEX, true)]
#[case::batch_item_post("POST", "/vertex_ai/v1/batches/777", VERTEX, true)]
#[case::double_escaped("POST", "/vertex_ai/v1/batches/job%252Fcancel", VERTEX, true)]
#[case::encoded_update("PUT", "/azure/v1/%66iles", AZURE, true)]
#[case::collection_put("PUT", "/azure/v1/files", AZURE, true)]
#[tokio::test]
async fn the_booted_app_keeps_the_batch_and_file_routes_under_family_prefixes(
    #[case] method: &str,
    #[case] path: &str,
    #[case] marker: &str,
    #[case] family: bool,
) {
    let app = router(keyed_state(), Router::new(), Router::new());
    let (_status, text) = answered(&app, keyed(method, path)).await;
    assert_eq!(text.contains(marker), family, "{text}");
}

#[rstest]
#[case::files("GET", "/azure/v1/%66iles/abc?limit=bad", 422, "limit")]
#[case::list("GET", "/milvus/v1%2F%62atches?limit=101", 400, "limit")]
#[case::upload("POST", "/azure/v1/%66iles", 422, "file")]
#[case::create("POST", "/vertex_ai/v1/%62atches", 400, "input_file_id")]
#[case::batch_empty("GET", "/vertex_ai/v1/batches/", 404, "Not Found")]
#[case::file_empty("DELETE", "/azure/v1/files/", 404, "Not Found")]
#[case::read_empty("GET", "/azure_ai/v1/files%2F", 404, "Not Found")]
#[tokio::test]
async fn native_validation_handles_encoded_paths_and_empty_ids(
    #[case] method: &str,
    #[case] path: &str,
    #[case] status: u16,
    #[case] detail: &str,
) {
    let app = router(keyed_state(), Router::new(), Router::new());
    let (actual, text) = answered(&app, keyed(method, path)).await;
    assert_eq!(actual.as_u16(), status, "{text}");
    assert!(text.contains(detail), "{text}");
}

#[rstest]
#[case::cancel(
    "POST",
    "/vertex_ai/v1/batches/job%2Fcancel",
    "/vertex_ai/v1/batches/job%2Fcancel"
)]
#[case::batch(
    "POST",
    "/vertex-ai/v1%2Fbatches/a%252Fb%2Fc%61ncel?q=%3F",
    "/vertex-ai/v1/batches/a%252Fb%2Fc%61ncel?q=%3F"
)]
#[case::files(
    "GET",
    "/azure/v1/%66iles/abc%23%3F%25?x=%2F&x=2",
    "/azure/v1/files/abc%23%3F%25?x=%2F&x=2"
)]
#[case::delete(
    "DELETE",
    "/azure_ai/v1/files%2Ffile%2F1",
    "/azure_ai/v1/files/file%2F1"
)]
#[tokio::test]
async fn native_items_keep_the_raw_id_and_query(
    #[case] method: &str,
    #[case] path: &str,
    #[case] expected: &str,
) {
    let state = keyed_state();
    let ps = PassThroughState::new(&state).unwrap();
    let echo = any(|uri: Uri, request: Request| async move {
        assert_eq!(request.extensions().get::<u32>(), Some(&42_u32));
        uri.to_string()
    });
    let native = Router::new()
        .route("/{provider}/v1/batches/{*batch_id}", echo.clone())
        .route("/{provider}/v1/files/{*rest}", echo);
    let app = with_key_auth(mount(native, &ps), &state);
    let mut request = keyed(method, path);
    request.extensions_mut().insert(42_u32);
    let answer = answered(&app, request).await;
    assert_eq!(answer, (StatusCode::OK, expected.to_owned()));
}

#[tokio::test]
async fn an_encoded_create_keeps_one_capture_and_the_caller() {
    let state = keyed_state();
    let ps = PassThroughState::new(&state).unwrap();
    let native = Router::new().route(
        "/{provider}/v1/batches",
        post(
            |Path(provider): Path<String>, request: Request| async move {
                assert!(request.extensions().get::<AuthContext>().is_some());
                provider
            },
        ),
    );
    let app = with_key_auth(mount(native, &ps), &state);
    let answer = answered(&app, keyed("POST", "/azure/v1%2Fbatches")).await;
    assert_eq!(answer, (StatusCode::OK, "azure".to_owned()));
}
