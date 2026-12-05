use super::error::CallError;
use crate::mcp::ops_auth::byok::{ByokChecks, ByokError, ChallengeDetail, CredentialRead, Lookup};
use crate::mcp::ops_auth::oauth::user_oauth_headers;
use crate::mcp::upstream_auth::failures::materialize_auth_headers;
use crate::mcp::upstream_auth::openapi::passthrough_token;
use crate::mcp::upstream_auth::tokens::extract_subject_token;
use crate::mcp::upstream_auth::{Headers, take_forwarded_authorization};
use crate::mcp::upstream_client::resolution::Resolution;
use crate::mcp::upstream_client::{Caller, UpstreamClients};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_mcp::credential_contracts::auth_spec::AuthSpecKind;
use betterlite_mcp::credential_contracts::server_spec::Subject;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::oauth_resource::challenge::byok_www_authenticate;
use betterlite_mcp::outbound_credentials::adapter::{UserPrincipal, to_server_spec, to_subject};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use futures_util::future::BoxFuture;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::future::ready;
pub type OAuthRead = dyn for<'call> Fn(
        &'call MCPServer,
        &'call str,
    ) -> BoxFuture<'call, Result<Option<SecretString>, TokenResolutionError>>
    + Send
    + Sync;
#[derive(Default, Deserialize)]
pub(super) struct Identity {
    pub user_id: Option<String>,
    team_id: Option<String>,
    org_id: Option<String>,
}
impl Identity {
    #[must_use]
    pub(super) fn subject(&self, token: Option<&SecretString>) -> Subject {
        to_subject(
            Some(&UserPrincipal {
                user_id: self.user_id.clone(),
                team_id: self.team_id.clone(),
                org_id: self.org_id.clone(),
            }),
            token.map(ExposeSecret::expose_secret),
        )
    }
}
pub(super) fn identity(auth: Option<&UserAPIKeyAuth>) -> Result<Identity, CallError> {
    match auth {
        Some(record) => {
            let encoded = SecretString::from(serde_json::to_string(record)?);
            Ok(serde_json::from_str(encoded.expose_secret())?)
        }
        None => Ok(Identity::default()),
    }
}
pub async fn byok_header<Store: CredentialRead>(
    checks: &ByokChecks<'_, Store>,
    server: &MCPServer,
    user: Option<&str>,
    header: Option<&SecretString>,
) -> Result<Option<SecretString>, CallError> {
    if !server.fields.is_byok {
        return Ok(header.cloned());
    }
    if let Some(supplied) = header {
        checks.check(server, user).await?;
        return Ok(Some(supplied.clone()));
    }
    if let Lookup::Credential(Some(stored)) = checks.lookup(server, user).await? {
        return Ok(Some(stored));
    }
    Err(CallError::Byok(ByokError::Challenge {
        status: 401,
        detail: ChallengeDetail {
            error: "byok_auth_required",
            server_id: server.fields.server_id.clone(),
            server_name: server
                .fields
                .server_name
                .as_ref()
                .unwrap_or(&server.fields.name)
                .clone(),
            message: "No stored credential found for this BYOK server. Complete the OAuth authorization flow to provide your API key.",
        },
        www_authenticate: Some(byok_www_authenticate(
            checks.proxy_base_url,
            checks.root_path,
        )),
    }))
}
pub async fn stored_oauth_headers(
    read: &OAuthRead,
    server: &MCPServer,
    incoming: Option<&Headers>,
    auth: Option<&UserAPIKeyAuth>,
) -> Result<Option<Headers>, CallError> {
    let Some(authenticated) = auth else {
        return Ok(incoming.cloned());
    };
    if !server.needs_user_oauth_token() || incoming.is_some() || to_server_spec(server)?.is_some() {
        return Ok(incoming.cloned());
    }
    let principal = identity(Some(authenticated))?;
    let Some(user) = principal
        .user_id
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return Ok(incoming.cloned());
    };
    match read(server, user).await {
        Ok(token) => Ok(user_oauth_headers(server, Some(ready(token)))
            .await
            .or_else(|| incoming.cloned())),
        Err(_error) => {
            tracing::debug!(
                "call_tool: per-user token lookup failed for user={user} server={}",
                server.fields.server_id
            );
            Ok(incoming.cloned())
        }
    }
}
pub struct OpenApiAuthInput<'call> {
    pub server: &'call MCPServer,
    pub oauth: Option<&'call Headers>,
    pub credential: Option<&'call AuthValue>,
    pub caller: Caller<'call>,
    pub forwarded: Option<Headers>,
}
pub async fn resolve_openapi_upstream_auth(
    clients: &UpstreamClients,
    read: &OAuthRead,
    input: OpenApiAuthInput<'_>,
    context: &mut McpContext,
) -> Result<(Option<Headers>, Option<Headers>), CallError> {
    let Some(spec) = to_server_spec(input.server)? else {
        let stored = if input.oauth.is_some() {
            None
        } else {
            stored_oauth_headers(read, input.server, None, input.caller.auth).await?
        };
        return Ok((stored, input.forwarded));
    };
    let (token, forwarded) = openapi_subject(&input, spec.config.kind())?;
    let resolution = Resolution {
        server: input.server,
        spec: &spec,
        subject: identity(input.caller.auth)?.subject(token.as_ref()),
        root_path: input.caller.root_path,
    };
    let mut headers = forwarded.unwrap_or_default();
    let auth = clients
        .resolve_v2_auth(resolution, &mut headers, context)
        .await?;
    Ok((
        materialize_auth_headers(auth.as_deref())?,
        (!headers.is_empty()).then_some(headers),
    ))
}
fn openapi_subject(
    input: &OpenApiAuthInput<'_>,
    kind: AuthSpecKind,
) -> Result<(Option<SecretString>, Option<Headers>), CallError> {
    Ok(match kind {
        AuthSpecKind::TokenExchange | AuthSpecKind::IdJag => (
            extract_subject_token(input.oauth, input.caller.raw_headers, input.caller.auth)?,
            input.forwarded.clone(),
        ),
        AuthSpecKind::Passthrough => {
            let (inbound, remaining) = take_forwarded_authorization(input.forwarded.as_ref());
            (passthrough_token(input.credential).or(inbound), remaining)
        }
        AuthSpecKind::None
        | AuthSpecKind::ApiKey
        | AuthSpecKind::AuthorizationCode
        | AuthSpecKind::ClientCredentials
        | AuthSpecKind::AwsSigv4 => (None, input.forwarded.clone()),
    })
}
