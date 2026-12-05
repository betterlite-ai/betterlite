use super::{Caller, ClientError};
use crate::mcp::upstream_auth::{Headers, has_header};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::credential_contracts::auth_spec::{AuthResolution, AuthSpecKind};
use betterlite_mcp::credential_contracts::server_spec::{ServerSpec, Subject};
use betterlite_mcp::outbound_credentials::adapter::{UserPrincipal, to_subject};
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

#[derive(Default, Deserialize)]
pub(super) struct Identity {
    #[serde(rename = "user_id")]
    pub(super) user: Option<String>,
    #[serde(rename = "team_id")]
    pub(super) team: Option<String>,
    #[serde(rename = "org_id")]
    pub(super) org: Option<String>,
}

pub(super) fn identity(auth: Option<&UserAPIKeyAuth>) -> Result<Identity, serde_json::Error> {
    match auth {
        None => Ok(Identity::default()),
        Some(value) => {
            let encoded = SecretString::from(serde_json::to_string(value)?);
            serde_json::from_str(encoded.expose_secret())
        }
    }
}

pub(super) fn subject(
    caller: &Caller<'_>,
    token: Option<&SecretString>,
) -> Result<Subject, ClientError> {
    let principal = identity(caller.auth)?;
    Ok(to_subject(
        Some(&UserPrincipal {
            user_id: principal.user,
            team_id: principal.team,
            org_id: principal.org,
        }),
        token.map(ExposeSecret::expose_secret),
    ))
}

#[must_use]
pub fn choose_headers(
    kind: AuthSpecKind,
    header: Option<&str>,
    source: AuthResolution,
    headers: &mut Headers,
) -> (bool, AuthResolution) {
    let Some(name) = header.filter(|_name| !headers.is_empty()) else {
        let selected = if source == AuthResolution::NoAuth && !headers.is_empty() {
            AuthResolution::ExtraHeaders
        } else {
            source
        };
        return (true, selected);
    };
    if !has_header(headers, name) {
        return (true, source);
    }
    if matches!(
        kind,
        AuthSpecKind::TokenExchange
            | AuthSpecKind::AuthorizationCode
            | AuthSpecKind::IdJag
            | AuthSpecKind::ClientCredentials
    ) {
        headers.retain(|key, _value| !key.eq_ignore_ascii_case(name));
        (true, source)
    } else {
        (false, AuthResolution::ExtraHeaders)
    }
}

#[derive(Clone, Copy)]
pub struct LegacyState {
    pub auth_type: Option<MCPAuth>,
    pub supplied: bool,
    pub value: bool,
}

#[must_use]
pub fn legacy_source(state: LegacyState, headers: &Headers, name: Option<&str>) -> AuthResolution {
    if state.auth_type == Some(MCPAuth::AwsSigv4) {
        AuthResolution::AwsSigv4
    } else if has_header(headers, name.unwrap_or("Authorization")) {
        AuthResolution::ExtraHeaders
    } else if state.supplied {
        AuthResolution::PerRequestHeader
    } else if state.value {
        AuthResolution::StaticToken
    } else if headers.is_empty() {
        AuthResolution::NoAuth
    } else {
        AuthResolution::ExtraHeaders
    }
}

pub struct Resolution<'call> {
    pub server: &'call MCPServer,
    pub spec: &'call ServerSpec,
    pub subject: Subject,
    pub root_path: &'call str,
}
