#![cfg(test)]

use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use rstest::rstest;

use crate::auth::route_match::admit;

// the route-match gate refuses both legacy paths before authentication and answers 404
#[rstest]
#[case::update("PATCH", "/organization/update")]
#[case::delete("DELETE", "/organization/delete")]
fn production_gate_rejects_legacy_paths(#[case] method: &str, #[case] path: &str) {
    let response = admit(path, method).unwrap_err().into_response();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
