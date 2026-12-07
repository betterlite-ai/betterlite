#![cfg(test)]

use axum::http::StatusCode;
use axum::response::IntoResponse as _;

use crate::auth::route_match::admit;

// the route-match gate refuses both legacy paths before authentication and answers 404
#[test]
fn production_gate_rejects_legacy_paths() {
    for (method, path) in [
        ("PATCH", "/organization/update"),
        ("DELETE", "/organization/delete"),
    ] {
        let response = admit(path, method).unwrap_err().into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
