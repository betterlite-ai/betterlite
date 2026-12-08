pub mod failures;
pub mod openapi;
pub mod stdio;
mod tests;
pub mod tokens;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_mcp::credentials::{CredentialError, strip_auth_scheme};
use betterlite_mcp::outbound_credentials::adapter::to_server_spec;
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;
use subtle::ConstantTimeEq as _;
use thiserror::Error;

pub type Headers = BTreeMap<String, SecretString>;
pub type RawHeaders = [(String, SecretString)];

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("could not read the admitted credential")]
    Admission(#[from] serde_json::Error),
    #[error(transparent)]
    Spec(#[from] CredError),
    #[error(transparent)]
    Credential(#[from] CredentialError),
}

#[derive(Deserialize)]
struct Admission {
    api_key: Option<SecretString>,
}

#[must_use]
pub fn raw_header_value<'headers>(
    headers: &'headers RawHeaders,
    name: &str,
) -> Option<&'headers SecretString> {
    headers
        .iter()
        .find(|(key, _value)| key.to_lowercase() == name)
        .map(|(_key, value)| value)
}

#[must_use]
pub fn has_explicit_admission_header(headers: &RawHeaders) -> bool {
    raw_header_value(headers, "x-litellm-api-key")
        .is_some_and(|value| !value.expose_secret().is_empty())
}

pub fn auth_is_admission_cred(
    headers: &RawHeaders,
    auth: Option<&UserAPIKeyAuth>,
) -> Result<bool, AuthError> {
    let admission = raw_header_value(headers, "x-litellm-api-key")
        .filter(|value| !value.expose_secret().is_empty());
    let authorization = raw_header_value(headers, "authorization")
        .filter(|value| !value.expose_secret().is_empty());
    if let (Some(key), Some(bearer)) = (admission, authorization) {
        let left = SecretString::from(strip_auth_scheme(key.expose_secret(), "Bearer"));
        let right = SecretString::from(strip_auth_scheme(bearer.expose_secret(), "Bearer"));
        return Ok(bool::from(
            left.expose_secret()
                .as_bytes()
                .ct_eq(right.expose_secret().as_bytes()),
        ));
    }
    let Some(principal) = auth.filter(|_principal| admission.is_none()) else {
        return Ok(false);
    };
    // The auth type exposes its serialized contract but keeps credential fields private.
    let encoded = SecretString::from(serde_json::to_string(principal)?);
    let projected: Admission = serde_json::from_str(encoded.expose_secret())?;
    Ok(projected
        .api_key
        .is_some_and(|value| !value.expose_secret().is_empty()))
}

pub fn should_strip_caller_auth(
    server: &MCPServer,
    headers: &RawHeaders,
    auth: Option<&UserAPIKeyAuth>,
) -> Result<bool, AuthError> {
    if server.fields.auth_type == Some(MCPAuth::Oauth2TokenExchange)
        || server.has_client_credentials()
    {
        return Ok(true);
    }
    if server.fields.auth_type == Some(MCPAuth::Oauth2) && to_server_spec(server)?.is_some() {
        return Ok(true);
    }
    let delegated = server.is_oauth_delegate()
        || (server.fields.auth_type == Some(MCPAuth::Oauth2)
            && server.fields.delegate_auth_to_upstream);
    if !server.is_oauth_passthrough() && !delegated {
        return Ok(false);
    }
    let explicit = has_explicit_admission_header(headers);
    if delegated {
        return Ok(!explicit || auth_is_admission_cred(headers, auth)?);
    }
    Ok(auth_is_admission_cred(headers, auth)? || (auth.is_none() && !explicit))
}

#[must_use]
pub(crate) fn has_header(headers: &Headers, name: &str) -> bool {
    headers
        .iter()
        .any(|(header_name, _header_value)| header_name.eq_ignore_ascii_case(name))
}

#[must_use]
pub(crate) fn without_header(headers: &Headers, name: &str) -> Option<Headers> {
    let filtered: Headers = headers
        .iter()
        .filter(|(key, _value)| !key.eq_ignore_ascii_case(name))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!filtered.is_empty()).then_some(filtered)
}

pub fn client_forwarded_auth_headers(
    server: &MCPServer,
    oauth2: Option<&Headers>,
    headers: &RawHeaders,
    auth: Option<&UserAPIKeyAuth>,
) -> Result<Option<Headers>, AuthError> {
    let Some(forwarded) = oauth2.filter(|values| !values.is_empty()) else {
        return Ok(None);
    };
    if should_strip_caller_auth(server, headers, auth)? {
        Ok(without_header(forwarded, "Authorization"))
    } else {
        Ok(Some(forwarded.clone()))
    }
}

#[must_use]
pub fn take_forwarded_authorization(
    headers: Option<&Headers>,
) -> (Option<SecretString>, Option<Headers>) {
    let Some(values) = headers else {
        return (None, None);
    };
    if !has_header(values, "Authorization") {
        return (None, Some(values.clone()));
    }
    let authorization = values
        .iter()
        .find(|(name, _value)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_name, value)| value.clone());
    (authorization, without_header(values, "Authorization"))
}

#[must_use]
pub fn consumes_caller_auth(server: &MCPServer) -> bool {
    server.is_true_passthrough()
        || server.is_oauth_delegate()
        || server.is_oauth_passthrough()
        || (server.fields.auth_type == Some(MCPAuth::Oauth2)
            && server.fields.delegate_auth_to_upstream
            && !server.has_client_credentials())
}

#[must_use]
pub fn caller_auth_fans_out(server: &MCPServer, scope: Option<&[MCPServer]>) -> bool {
    scope.is_some_and(|servers| {
        servers.iter().any(|other| {
            other.fields.server_id != server.fields.server_id && consumes_caller_auth(other)
        })
    })
}
