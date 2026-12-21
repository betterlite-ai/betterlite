use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/public/providers", "get_supported_providers"),
    ("GET", "/public/providers/fields", "get_provider_fields"),
    ("GET", "/public/endpoints", "get_supported_endpoints"),
];
