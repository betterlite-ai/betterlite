use crate::bridge_credentials::is_bridge_envelope_shaped;
use crate::session_credentials::is_session_bearer_shaped;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ast-grep-ignore: no-long-names
use self::is_gateway_admission_credential as is_gateway;
mod tests;

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct EgressHeaders {
    pub oauth2_headers: BTreeMap<String, String>,
    pub raw_headers: Vec<(String, String)>,
    pub mcp_auth_header: Option<String>,
    pub mcp_server_auth_headers: BTreeMap<String, BTreeMap<String, String>>,
}

#[must_use]
// ast-grep-ignore: no-long-names, no-one-line-functions - B4679 requires this public credential predicate
pub fn is_gateway_admission_credential(value: Option<&str>) -> bool {
    value.is_some_and(|token| is_session_bearer_shaped(token) || is_bridge_envelope_shaped(token))
}

#[must_use]
// ast-grep-ignore: no-long-names
pub fn scrub_gateway_admission_credentials(
    admitted: bool,
    mut headers: EgressHeaders,
) -> EgressHeaders {
    if admitted
        || is_gateway(
            headers
                .oauth2_headers
                .get("Authorization")
                .map(String::as_str),
        )
    {
        headers.oauth2_headers.clear();
    }
    headers.raw_headers.retain(|(name, value)| {
        !(is_gateway(Some(value)) || admitted && name.eq_ignore_ascii_case("authorization"))
    });
    if is_gateway(headers.mcp_auth_header.as_deref()) {
        headers.mcp_auth_header = None;
    }
    headers.mcp_server_auth_headers.retain(|_, values| {
        values.retain(|_, value| !is_gateway(Some(value)));
        !values.is_empty()
    });
    headers
}
