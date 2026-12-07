use betterlite_mcp::wire_compat::errors::{HttpException, UpstreamAuthError};

use crate::api::mcp_rest_tools::facts::RequestFacts;

// LiteLLM's _relay_upstream_auth_http_exception: keep the upstream challenge and name the protected resource
#[must_use]
pub fn relay_upstream_auth_http_exception(
    error: &UpstreamAuthError,
    facts: &RequestFacts,
) -> HttpException {
    error.to_http_exception(facts.base_url.as_deref(), Some(facts.request_path.as_str()))
}
