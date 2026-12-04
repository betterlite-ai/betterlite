use super::{AuthError, Headers, RawHeaders, auth_is_admission_cred};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::credentials::strip_auth_scheme;
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};

#[must_use]
pub fn extract_bearer_token(
    oauth2: Option<&Headers>,
    headers: &RawHeaders,
) -> Option<SecretString> {
    let value = oauth2
        .and_then(|values| values.get("Authorization"))
        .or_else(|| {
            headers
                .iter()
                .rev()
                .find(|(name, _value)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_name, value)| value)
        })?;
    if value.expose_secret().is_empty() {
        return None;
    }
    Some(SecretString::from(strip_auth_scheme(
        value.expose_secret(),
        "Bearer",
    )))
}

pub fn extract_subject_token(
    oauth2: Option<&Headers>,
    headers: &RawHeaders,
    auth: Option<&UserAPIKeyAuth>,
) -> Result<Option<SecretString>, AuthError> {
    if auth_is_admission_cred(headers, auth)? {
        return Ok(None);
    }
    Ok(extract_bearer_token(oauth2, headers)
        .filter(|token| !token.expose_secret().starts_with("sk-")))
}

pub fn obo_subject_token(
    server: &MCPServer,
    headers: &RawHeaders,
    auth: Option<&UserAPIKeyAuth>,
) -> Result<Option<SecretString>, AuthError> {
    match server.fields.auth_type {
        Some(MCPAuth::Oauth2TokenExchange) => extract_subject_token(None, headers, auth),
        None
        | Some(
            MCPAuth::None
            | MCPAuth::ApiKey
            | MCPAuth::BearerToken
            | MCPAuth::Basic
            | MCPAuth::Authorization
            | MCPAuth::Token
            | MCPAuth::Oauth2
            | MCPAuth::AwsSigv4
            | MCPAuth::Oauth2IdJag
            | MCPAuth::TruePassthrough
            | MCPAuth::OauthDelegate,
        ) => Ok(None),
    }
}

#[must_use]
pub fn obo_retry_applies(server: &MCPServer, subject: Option<&SecretString>) -> bool {
    server.fields.auth_type == Some(MCPAuth::Oauth2IdJag)
        || (server.fields.auth_type == Some(MCPAuth::Oauth2TokenExchange)
            && subject.is_some_and(|token| !token.expose_secret().is_empty()))
}
