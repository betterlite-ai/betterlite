use super::{Caller, Error, UpstreamClients};
use crate::mcp::debug::auth_diagnostics::record_auth_resolution;
use crate::mcp::upstream_auth::{Headers, has_header};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::credential_contracts::auth_spec::{AuthResolution, AuthSpecKind};
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_mcp::credential_contracts::server_spec::{ServerSpec, Subject};
use betterlite_mcp::credentials::ResolvedAuth;
use betterlite_mcp::outbound_credentials::adapter::challenge::{
    raise_token_exchange_challenge, raise_user_oauth_challenge,
};
use betterlite_mcp::outbound_credentials::adapter::errors::raise_public;
use betterlite_mcp::outbound_credentials::adapter::{UserPrincipal, to_subject};
use betterlite_mcp::outbound_credentials::resolver::source::resolve_with_source;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Default, Deserialize)]
pub(super) struct Identity {
    pub(super) user_id: Option<String>,
    pub(super) team_id: Option<String>,
    pub(super) org_id: Option<String>,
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

pub(super) fn subject(caller: &Caller<'_>, token: Option<&SecretString>) -> Result<Subject, Error> {
    let principal = identity(caller.auth)?;
    Ok(to_subject(
        Some(&UserPrincipal {
            user_id: principal.user_id,
            team_id: principal.team_id,
            org_id: principal.org_id,
        }),
        token.map(|value| value.expose_secret()),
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

pub struct LegacyState {
    pub aws: bool,
    pub supplied: bool,
    pub value: bool,
}

#[must_use]
pub fn legacy_source(state: LegacyState, headers: &Headers, name: Option<&str>) -> AuthResolution {
    if state.aws {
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

impl UpstreamClients {
    pub async fn resolve_v2_auth(
        &self,
        input: Resolution<'_>,
        headers: &mut Headers,
        context: &mut McpContext,
    ) -> Result<Option<Arc<dyn ResolvedAuth>>, Error> {
        let credential =
            resolve_with_source(&self.services.credentials, &input.subject, input.spec)
                .await
                .map_err(|error| {
                    record_auth_resolution(
                        context,
                        &input.server.fields.server_id,
                        AuthResolution::Failed,
                    );
                    self.credential_error(
                        input.server,
                        input.spec.config.kind(),
                        input.root_path,
                        error,
                    )
                })?;
        let (keep, source) = choose_headers(
            input.spec.config.kind(),
            credential.auth.header_name(),
            credential.source,
            headers,
        );
        record_auth_resolution(context, &input.server.fields.server_id, source);
        Ok(keep.then_some(credential.auth))
    }

    pub(super) fn credential_error(
        &self,
        server: &MCPServer,
        kind: AuthSpecKind,
        root: &str,
        source: CredError,
    ) -> Error {
        let response = if let CredError::Unauthorized(details) = &source {
            match kind {
                AuthSpecKind::AuthorizationCode => {
                    raise_user_oauth_challenge(server, root, &self.settings.scalar_root_path)
                }
                AuthSpecKind::TokenExchange => raise_token_exchange_challenge(
                    server,
                    root,
                    &self.settings.scalar_root_path,
                    details.claims.as_deref(),
                ),
                AuthSpecKind::ClientCredentials
                | AuthSpecKind::IdJag
                | AuthSpecKind::ApiKey
                | AuthSpecKind::Passthrough
                | AuthSpecKind::None
                | AuthSpecKind::AwsSigv4 => raise_public(&source),
            }
        } else {
            raise_public(&source)
        };
        Error::Credential {
            response,
            source: Box::new(source),
        }
    }
}
