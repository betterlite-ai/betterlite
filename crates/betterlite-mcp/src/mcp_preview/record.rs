use betterlite_db::mcp_stored_contracts::pinned::MCPInfo;
use betterlite_db::mcp_stored_contracts::secret::StoredSecret;
use betterlite_db::mcp_stored_contracts::{MCPAuth, MCPTransport};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;

use super::prepare::PrepareError;
use crate::server_payload::request::{NewMCPServerRequest, OrderedMap};
use crate::server_record::{MCPServer, OAuth2Flow};

#[derive(Serialize)]
pub struct OAuthCredentials<'request> {
    pub client_id: Option<&'request str>,
    pub client_secret: Option<&'request StoredSecret>,
    pub scopes: Option<&'request [String]>,
}

#[must_use]
pub fn extract_credentials(request: &NewMCPServerRequest) -> OAuthCredentials<'_> {
    let credentials = request.credentials.as_ref();
    OAuthCredentials {
        client_id: credentials.and_then(|value| value.client_id.as_ref()?.as_deref()),
        client_secret: credentials.and_then(|value| value.client_secret.as_ref()?.as_ref()),
        scopes: credentials.and_then(|value| value.scopes.as_ref()?.as_deref()),
    }
}

#[derive(Serialize)]
struct PreviewRecord<'request> {
    server_id: &'request str,
    name: &'request str,
    url: &'request Option<String>,
    transport: MCPTransport,
    auth_type: Option<MCPAuth>,
    mcp_info: &'request Option<MCPInfo>,
    timeout: Option<f64>,
    command: &'request Option<String>,
    args: &'request [String],
    env: &'request OrderedMap,
    static_headers: &'request Option<OrderedMap>,
    #[serde(flatten)]
    credentials: OAuthCredentials<'request>,
    issuer: &'request Option<String>,
    token_url: &'request Option<String>,
    authorization_url: &'request Option<String>,
    registration_url: &'request Option<String>,
    oauth2_flow: Option<OAuth2Flow>,
    instructions: &'request Option<String>,
}

pub(super) fn preview_server(request: &NewMCPServerRequest) -> Result<MCPServer, PrepareError> {
    let credentials = extract_credentials(request);
    let record = PreviewRecord {
        server_id: preview_id(request),
        name: request
            .alias
            .as_deref()
            .or(request.server_name.as_deref())
            .unwrap_or_default(),
        url: &request.url,
        transport: request.transport,
        auth_type: request.auth_type,
        mcp_info: &request.mcp_info,
        timeout: request.timeout,
        command: &request.command,
        args: &request.args,
        env: &request.env,
        static_headers: &request.static_headers,
        oauth2_flow: oauth_flow(request, &credentials),
        credentials,
        issuer: &request.issuer,
        token_url: &request.token_url,
        authorization_url: &request.authorization_url,
        registration_url: &request.registration_url,
        instructions: &request.instructions,
    };
    // Round-trip the narrow typed projection to reuse the server record's defaults and validation.
    let encoded = SecretString::from(serde_json::to_string(&record)?);
    Ok(serde_json::from_str(encoded.expose_secret())?)
}

fn preview_id(request: &NewMCPServerRequest) -> &str {
    match request.auth_type {
        None
        | Some(
            MCPAuth::None
            | MCPAuth::ApiKey
            | MCPAuth::BearerToken
            | MCPAuth::Basic
            | MCPAuth::Authorization
            | MCPAuth::Token,
        ) => "",
        Some(
            MCPAuth::Oauth2
            | MCPAuth::AwsSigv4
            | MCPAuth::Oauth2TokenExchange
            | MCPAuth::Oauth2IdJag
            | MCPAuth::TruePassthrough
            | MCPAuth::OauthDelegate,
        ) => request.server_id.as_deref().unwrap_or_default(),
    }
}

fn oauth_flow(
    request: &NewMCPServerRequest,
    credentials: &OAuthCredentials<'_>,
) -> Option<OAuth2Flow> {
    let flow = request.oauth2_flow.or_else(|| {
        (credentials.client_id.is_some()
            && credentials.client_secret.is_some()
            && request.token_url.is_some())
        .then_some(OAuth2Flow::ClientCredentials)
    });
    if flow == Some(OAuth2Flow::ClientCredentials) && request.token_url.is_none() {
        None
    } else {
        flow
    }
}
