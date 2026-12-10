#![cfg(test)]

use axum::http::StatusCode;
use axum::response::IntoResponse as _;

use crate::auth::route_match::admit;

// the route-match gate still refuses the legacy update path before authentication and answers 404
#[test]
fn production_gate_rejects_legacy_update_path() {
    let response = admit("/organization/update", "PATCH")
        .unwrap_err()
        .into_response();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// B827's delete route is admitted, so the gate hands it to authentication instead of answering 404
#[test]
fn production_gate_admits_organization_delete() {
    admit("/organization/delete", "DELETE").unwrap();
}
