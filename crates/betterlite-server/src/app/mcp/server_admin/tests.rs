#![cfg(test)]

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use rstest::rstest;
use tower::ServiceExt as _;

use crate::app::mcp::mount;
use crate::auth::route_match::admit;
use crate::routes::tests::{empty_config, state_for};

#[rstest]
#[case::create(Method::POST, "/v1/mcp/server")]
#[case::import(Method::POST, "/v1/mcp/server/import")]
#[case::update(Method::PUT, "/v1/mcp/server")]
#[case::delete(Method::DELETE, "/v1/mcp/server/github")]
#[case::make_public(Method::POST, "/v1/mcp/make_public")]
#[tokio::test]
async fn every_admin_path_answers_through_the_keyed_mount(
    #[case] method: Method,
    #[case] path: &str,
) {
    let state = state_for(&empty_config());
    let app = mount(Router::new(), &state);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND, "{path}");
}

// the route gate answers 404 for a path no area admits, before any admin handler runs
#[rstest]
#[case::create("POST", "/v1/mcp/server")]
#[case::import("POST", "/v1/mcp/server/import")]
#[case::update("PUT", "/v1/mcp/server")]
#[case::delete("DELETE", "/v1/mcp/server/github")]
#[case::make_public("POST", "/v1/mcp/make_public")]
fn the_route_gate_admits_every_admin_path(#[case] method: &str, #[case] route: &str) {
    admit(route, method).unwrap();
}
