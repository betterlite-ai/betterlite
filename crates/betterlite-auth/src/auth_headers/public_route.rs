// _normalize_public_auth_route: every route but the root loses its trailing slashes.
#[must_use]
pub fn normalize_public_auth_route(route: &str) -> String {
    if route != "/" && route.ends_with('/') {
        return route.trim_end_matches('/').to_owned();
    }
    route.to_owned()
}

// _route_requires_auth_despite_public: only the metrics route can require auth while public, and only when the
// configured flag is anything but the boolean false. general_settings is never read here.
#[must_use]
pub fn requires_auth_despite_public(route: &str, require_auth_for_metrics_endpoint: bool) -> bool {
    normalize_public_auth_route(route) == "/metrics" && require_auth_for_metrics_endpoint
}
