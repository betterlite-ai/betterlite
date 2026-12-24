#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{ALLOW, AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderValue, Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::mount;
use crate::app::inference::router_calls::router_calls;
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const CONFIG: &str = "general_settings:
  master_key: sk-master
model_list:
  - model_name: gemini-2.0-flash
    litellm_params:
      model: gemini/gemini-2.0-flash
      api_key: studio-key
";

#[derive(Deserialize)]
struct DetailBody {
    detail: String,
}

#[derive(Deserialize)]
struct ModelObject {
    id: String,
    owned_by: String,
}

fn server() -> Arc<ServerState> {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    state_for(&loader.load(CONFIG).unwrap())
}

// application() hands the mounted routes to routes::router beside the chat routes, under the key check and the model info routes
fn application(state: &Arc<ServerState>) -> Router {
    let calls = router_calls(state).unwrap();
    let google = mount(Router::new(), state, &calls);
    router(Arc::clone(state), google, Router::new())
}

#[rstest]
#[case::v1beta_generate("/v1beta/models/gemini-2.0-flash:generateContent")]
#[case::v1beta_stream("/v1beta/models/gemini-2.0-flash:streamGenerateContent")]
#[case::v1beta_count("/v1beta/models/gemini-2.0-flash:countTokens")]
#[case::unversioned_generate("/models/gemini-2.0-flash:generateContent")]
#[case::unversioned_slashed_name("/models/publishers/google/gemini-2.0-flash:countTokens")]
#[tokio::test]
async fn a_genai_route_without_a_key_is_the_auth_401(#[case] path: &str) {
    let request = Request::post(path)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"contents":[]}"#))
        .unwrap();
    let response = application(&server()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_model_info_route_still_answers_beside_the_unversioned_prefix() {
    let request = Request::get("/models/gemini-2.0-flash")
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = application(&server()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let model: ModelObject = serde_json::from_slice(&body).unwrap();
    assert_eq!(model.id, "gemini-2.0-flash");
    assert_eq!(model.owned_by, "gemini");
}

// LiteLLM's GET /models/{model_id} meets a lone segment first, so a POST without a generate suffix or another method is its 405
#[rstest]
#[case::post_without_operation(Method::POST)]
#[case::put(Method::PUT)]
#[case::delete(Method::DELETE)]
#[tokio::test]
async fn another_method_on_the_model_info_path_is_its_405(#[case] method: Method) {
    let request = Request::builder()
        .method(method)
        .uri("/models/gemini-2.0-flash")
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = application(&server()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response.headers().get(ALLOW),
        Some(&HeaderValue::from_static("GET"))
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer: DetailBody = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer.detail, "Method Not Allowed");
}
