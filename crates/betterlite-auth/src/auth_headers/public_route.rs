#[must_use]
pub fn normalize_public_auth_route(route: &str) -> String {
    if route != "/" && route.ends_with('/') {
        return route.trim_end_matches('/').to_owned();
    }
    route.to_owned()
}

#[must_use]
pub fn requires_auth_despite_public(route: &str, metrics_required: bool) -> bool {
    if normalize_public_auth_route(route) != "/metrics" {
        return false;
    }
    metrics_required
}
