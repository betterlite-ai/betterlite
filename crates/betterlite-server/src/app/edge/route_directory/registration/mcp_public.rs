use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/v1/mcp/oauth/authorize", "byok_authorize_get"),
    ("POST", "/v1/mcp/oauth/authorize", "byok_authorize_post"),
];
