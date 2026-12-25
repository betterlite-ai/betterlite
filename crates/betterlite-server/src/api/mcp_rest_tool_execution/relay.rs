use betterlite_mcp::wire_compat::errors::{HttpException, UpstreamAuthError};

use crate::api::mcp_rest_tools::facts::RequestFacts;

// LiteLLM's _relay_upstream_auth_http_exception: keep the upstream challenge and name the protected resource
#[must_use]
pub fn relay_auth_exception(
    error: &UpstreamAuthError,
    facts: Option<&RequestFacts>,
) -> HttpException {
    facts.map_or_else(
        || error.to_http_exception(None, None),
        |request_facts| {
            error.to_http_exception(
                request_facts.base_url.as_deref(),
                Some(request_facts.request_path.as_str()),
            )
        },
    )
}
