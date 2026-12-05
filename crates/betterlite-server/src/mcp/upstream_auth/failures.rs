use super::{AuthError, Headers};
use crate::mcp::debug::preview::describe_upstream_http_failure;
use crate::mcp::debug::preview::upstream::UpstreamFailure;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_mcp::credential_contracts::server_spec::ServerSpec;
use betterlite_mcp::credentials::{Request, ResolvedAuth};
use betterlite_mcp::faults::list_outcomes::{ListFailure, upstream_auth_challenge};
use betterlite_mcp::outbound_credentials::adapter::to_server_spec;
use betterlite_mcp::server_record::MCPServer;
use betterlite_redact::secret::Redactor;
use secrecy::SecretString;
use std::collections::BTreeMap;

#[derive(Debug, PartialEq, Eq)]
pub struct AuthChallenge {
    pub status: u16,
    pub www_authenticate: Option<String>,
}

#[must_use]
pub fn upstream_auth_failure(failure: &ListFailure) -> Option<AuthChallenge> {
    upstream_auth_challenge(failure).map(|(status, www_authenticate)| AuthChallenge {
        status,
        www_authenticate,
    })
}

pub fn spec_fail_closed(server: &MCPServer) -> Result<Option<ServerSpec>, CredError> {
    let spec = to_server_spec(server)?;
    if spec.is_none() && server.fields.auth_type == Some(MCPAuth::Oauth2IdJag) {
        return Err(CredError::Misconfigured("oauth2_id_jag requires token_exchange_endpoint, id_jag_resource_token_endpoint, client_id, and a client_secret or client_private_key; refusing to fall back to a static credential.".to_owned()));
    }
    Ok(spec)
}

#[must_use]
pub fn upstream_failure_suffix(failure: &dyn UpstreamFailure, redactor: &Redactor) -> String {
    describe_upstream_http_failure(failure, redactor).map_or_else(String::new, |detail| {
        format!("\n  upstream exchange: {detail}")
    })
}

pub fn materialize_auth_headers(
    auth: Option<&dyn ResolvedAuth>,
) -> Result<Option<Headers>, AuthError> {
    let Some(credential) = auth else {
        return Ok(None);
    };
    let Some(name) = credential.header_name().filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let probe = Request {
        method: "GET".to_owned(),
        url: "http://localhost/".to_owned(),
        headers: BTreeMap::new(),
    };
    let resolved = credential.authenticate(probe)?;
    let value = resolved
        .headers
        .iter()
        .find(|(key, _value)| key.eq_ignore_ascii_case(name))
        .map(|(_key, value)| value)
        .filter(|value| !value.is_empty());
    Ok(value.map(|text| Headers::from([(name.to_owned(), SecretString::from(text.clone()))])))
}
