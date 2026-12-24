use axum::http::{Method, header::ALLOW};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::route_match::templates::check_route_access;

use crate::api::vector_file_routes::failure::detail_response;

// These static paths share the credential prefix but the rotation router owns their methods.
const MIGRATION_ROUTES: [&str; 2] = [
    "/credentials/migrate-encryption",
    "/credentials/migrate-encryption/check",
];

// Starlette uses the first partial match's method in Allow. Its :path converter accepts an empty name.
pub(super) fn methods(route: &str) -> Option<&'static [&'static str]> {
    if route == "/credentials" {
        return Some(&["POST", "GET"]);
    }
    let name = route.strip_prefix("/credentials/")?;
    if name.starts_with("by_name/") || check_route_access(name, &["by_model/{model_id}"]) {
        Some(&["GET", "DELETE", "PATCH"])
    } else {
        Some(&["DELETE", "PATCH"])
    }
}

pub(super) fn method_error(route: &str, method: &Method) -> Option<Response> {
    if MIGRATION_ROUTES.contains(&route) {
        return None;
    }
    let allowed = methods(route)?;
    if allowed.contains(&method.as_str()) {
        return None;
    }
    let response = detail_response(405, "Method Not Allowed");
    Some(([(ALLOW, *allowed.first()?)], response).into_response())
}
