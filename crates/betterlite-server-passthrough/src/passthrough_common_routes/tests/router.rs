use std::sync::Arc;

use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use rstest::rstest;

use super::support::{authenticated, request, send};
use super::testing::{ENVIRONMENT, Harness, harness};
use crate::passthrough_common_routes::alias::openai_alias_route;
use crate::passthrough_common_routes::router::{
    CommonRoutesDeps, common_routes_router, gemini_router,
};

async fn native() -> Response {
    (StatusCode::IM_A_TEAPOT, "native").into_response()
}

fn native_routes() -> Router {
    Router::new()
        .route("/{provider}/v1/files", get(native).post(native))
        .route("/{provider}/v1/files/{*rest}", get(native).post(native))
        .route("/{provider}/v1/batches", get(native).post(native))
}

async fn alias_get(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Response {
    let key = request
        .extensions()
        .get::<UserAPIKeyAuth>()
        .cloned()
        .expect("the test request is authenticated");
    openai_alias_route(&deps, &endpoint, request, &key).await
}

fn application(harness: &Harness) -> Router {
    let alias = Router::new()
        .route("/openai_passthrough/{*endpoint}", get(alias_get))
        .with_state(Arc::clone(&harness.deps));
    common_routes_router(Arc::clone(&harness.deps))
        .merge(gemini_router(Arc::clone(&harness.deps)))
        .merge(native_routes())
        .merge(alias)
}

#[rstest]
#[case::gemini_get("GET", "/gemini/v1/files")]
#[case::gemini_post("POST", "/gemini/v1/files")]
#[case::gemini_put("PUT", "/gemini/v1/files")]
#[case::gemini_delete("DELETE", "/gemini/v1/files")]
#[case::gemini_patch("PATCH", "/gemini/v1/files")]
#[case::cohere_get("GET", "/cohere/v1/files")]
#[case::cohere_post("POST", "/cohere/v1/files")]
#[case::cohere_put("PUT", "/cohere/v1/files")]
#[case::cohere_delete("DELETE", "/cohere/v1/files")]
#[case::cohere_patch("PATCH", "/cohere/v1/files")]
#[case::mistral_get("GET", "/mistral/v1/files")]
#[case::mistral_post("POST", "/mistral/v1/files")]
#[case::mistral_put("PUT", "/mistral/v1/files")]
#[case::mistral_delete("DELETE", "/mistral/v1/files")]
#[case::mistral_patch("PATCH", "/mistral/v1/files")]
#[case::typesafe_get("GET", "/typesafe/v1/files")]
#[case::typesafe_post("POST", "/typesafe/v1/files")]
#[case::typesafe_put("PUT", "/typesafe/v1/files")]
#[case::typesafe_delete("DELETE", "/typesafe/v1/files")]
#[case::typesafe_patch("PATCH", "/typesafe/v1/files")]
#[case::openrouter_get("GET", "/openrouter/v1/files")]
#[case::openrouter_post("POST", "/openrouter/v1/files")]
#[case::openrouter_put("PUT", "/openrouter/v1/files")]
#[case::openrouter_delete("DELETE", "/openrouter/v1/files")]
#[case::openrouter_patch("PATCH", "/openrouter/v1/files")]
#[case::anthropic_get("GET", "/anthropic/v1/files")]
#[case::anthropic_post("POST", "/anthropic/v1/files")]
#[case::anthropic_put("PUT", "/anthropic/v1/files")]
#[case::anthropic_delete("DELETE", "/anthropic/v1/files")]
#[case::anthropic_patch("PATCH", "/anthropic/v1/files")]
#[case::cursor_get("GET", "/cursor/v1/files")]
#[case::cursor_post("POST", "/cursor/v1/files")]
#[case::cursor_put("PUT", "/cursor/v1/files")]
#[case::cursor_delete("DELETE", "/cursor/v1/files")]
#[case::cursor_patch("PATCH", "/cursor/v1/files")]
#[case::passthrough_get("GET", "/openai_passthrough/v1/files")]
#[case::passthrough_post("POST", "/openai_passthrough/v1/files")]
#[case::passthrough_put("PUT", "/openai_passthrough/v1/files")]
#[case::passthrough_delete("DELETE", "/openai_passthrough/v1/files")]
#[case::passthrough_patch("PATCH", "/openai_passthrough/v1/files")]
#[tokio::test]
async fn every_route_and_method_reaches_the_pass_through(#[case] method: &str, #[case] uri: &str) {
    let harness = harness(&ENVIRONMENT);
    let response = send(application(&harness), authenticated(method, uri)).await;
    assert_eq!(response.status(), StatusCode::CREATED, "{method} {uri}");
    let calls = harness.parts.handler.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].endpoint, "v1/files");
}

#[tokio::test]
async fn the_native_route_keeps_openai_itself() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        application(&harness),
        authenticated("GET", "/openai/v1/files"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::IM_A_TEAPOT);
    assert!(harness.parts.handler.calls().is_empty());
}

#[tokio::test]
async fn the_alias_beats_the_native_batches_route() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        application(&harness),
        authenticated("POST", "/openai_passthrough/v1/batches"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.parts.handler.calls()[0].endpoint, "v1/batches");
}

#[tokio::test]
async fn common_routes_router_leaves_the_alias_get_out() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        harness.router(),
        authenticated("GET", "/openai_passthrough/v1/files"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn common_routes_router_leaves_gemini_out() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        harness.router(),
        authenticated("GET", "/gemini/v1beta/models/m:generateContent"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_native_status_and_body_survive_the_merge() {
    let harness = harness(&ENVIRONMENT);
    let response = send(application(&harness), request("GET", "/openai/v1/batches")).await;
    assert_eq!(response.status(), StatusCode::IM_A_TEAPOT);
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the response body reads");
    let text = String::from_utf8(bytes.to_vec()).expect("the response body is UTF-8");
    assert_eq!(text, "native");
}
