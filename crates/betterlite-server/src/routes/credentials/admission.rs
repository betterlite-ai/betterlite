use betterlite_auth::route_match::templates::check_route_access;

pub(super) fn matches(route: &str, method: &str) -> bool {
    let Some(suffix) = route.strip_prefix("/credentials") else {
        return false;
    };
    match (method, suffix) {
        ("GET" | "POST", "") => true,
        ("GET", path) => check_route_access(
            path,
            &["/by_name/{credential_name:path}", "/by_model/{model_id}"],
        ),
        ("PATCH" | "DELETE", path) => check_route_access(path, &["/{credential_name:path}"]),
        _ => false,
    }
}
