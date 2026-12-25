use http::HeaderMap;
use indexmap::IndexMap;

use crate::auth_admission::ports::TenantDestinations;
use crate::resolved_key::auth::UserAPIKeyAuth;

pub const DESTINATION_RESOLUTION_FAILED: &str = "OTel V2: tenant destination resolution failed";

// Best effort: a failure never stops authentication, and no destination is set when the pass raises.
pub fn seed_request_destinations(
    destinations: Option<&dyn TenantDestinations>,
    auth: &UserAPIKeyAuth,
    headers: Option<&HeaderMap>,
) {
    let Some(port) = destinations else {
        return;
    };
    if let Err(error) = port.seed(auth, &safe_headers(headers)) {
        tracing::debug!("{DESTINATION_RESOLUTION_FAILED}: {error}");
    }
}

// The request's headers as a lowercase-name map, empty without a request; the port reads the disable-callbacks flag.
#[must_use]
pub fn safe_headers(headers: Option<&HeaderMap>) -> IndexMap<String, String> {
    let Some(request_headers) = headers else {
        return IndexMap::new();
    };
    request_headers
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), latin1(value)))
        .collect()
}

// LiteLLM decodes header bytes as latin-1, so every byte keeps the same char code
fn latin1(value: &http::HeaderValue) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| char::from(*byte))
        .collect()
}
