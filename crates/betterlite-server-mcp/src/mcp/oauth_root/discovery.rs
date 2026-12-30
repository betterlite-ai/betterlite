pub(crate) mod openid;

mod tests;

use axum::Json;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::gateway_dcr::ports::{MintProxyCredential, ReloadUser};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::gateway_dcr::subject_token::ExchangeSubjectToken;
use betterlite_mcp::server_record::MCPServer;
use futures_util::future::BoxFuture;
use serde::Serialize;

use super::{
    JwtSigner, OauthRoot, RootState, server_by_name_or_id, single_oauth2_server, trusted_snapshot,
};
use crate::mcp::oauth_routes::ports::{OauthFlows, RequestParts, RouteAuth};

pub(crate) const OPENID_CONFIGURATION_PATH: &str = "/.well-known/openid-configuration";

const RESPONSE_TYPES: [&str; 1] = ["code"];
const GRANT_TYPES: [&str; 2] = ["authorization_code", "refresh_token"];
const CODE_CHALLENGE_METHODS: [&str; 1] = ["S256"];
const TOKEN_AUTH_METHODS: [&str; 1] = ["client_secret_post"];
const SIGNING_ALGORITHMS: [&str; 1] = ["RS256"];

// The RFC 8414 document LiteLLM builds; openid_configuration appends the two jwks fields.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct AsMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub response_types_supported: Vec<&'static str>,
    pub scopes_supported: Vec<String>,
    pub grant_types_supported: Vec<&'static str>,
    #[serde(rename = "code_challenge_methods_supported")]
    pub code_challenge_methods: Vec<&'static str>,
    #[serde(rename = "token_endpoint_auth_methods_supported")]
    pub token_auth_methods: Vec<&'static str>,
    pub registration_endpoint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jwks_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "id_token_signing_alg_values_supported")]
    pub id_token_algorithms: Option<Vec<&'static str>>,
}

#[derive(Debug)]
pub(crate) struct DiscoveryError {
    status: StatusCode,
    detail: String,
}

// FastAPI's HTTPException for a named server that is unknown or not an OAuth authorization server.
impl IntoResponse for DiscoveryError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(DetailBody {
                detail: self.detail,
            }),
        )
            .into_response()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DocumentKind {
    Named,
    Standard,
    Legacy,
}

// _build_oauth_authorization_server_response: the caller resolved the server and the request name.
pub(crate) fn authorization_server_response(
    request_base_url: &str,
    server_name: Option<&str>,
    issuer_path: Option<&str>,
    server: Option<&MCPServer>,
) -> Result<AsMetadata, DiscoveryError> {
    if let Some(name) = server_name
        && !server.is_some_and(|found| {
            found.fields.auth_type == Some(MCPAuth::Oauth2) || found.is_dcr_bridge()
        })
    {
        return Err(DiscoveryError {
            status: StatusCode::NOT_FOUND,
            detail: format!("MCP server '{name}' is not an OAuth authorization server"),
        });
    }
    let effective_name = server_name.or_else(|| server.map(display_name));
    let scopes_supported = server
        .and_then(|found| found.fields.scopes.clone())
        .filter(|scopes| !scopes.is_empty())
        .unwrap_or_default();
    Ok(AsMetadata {
        issuer: issuer(request_base_url, issuer_path, server_name),
        authorization_endpoint: endpoint(request_base_url, effective_name, "authorize"),
        token_endpoint: endpoint(request_base_url, effective_name, "token"),
        response_types_supported: RESPONSE_TYPES.to_vec(),
        scopes_supported,
        grant_types_supported: GRANT_TYPES.to_vec(),
        code_challenge_methods: CODE_CHALLENGE_METHODS.to_vec(),
        token_auth_methods: TOKEN_AUTH_METHODS.to_vec(),
        registration_endpoint: endpoint(request_base_url, effective_name, "register"),
        jwks_uri: None,
        id_token_algorithms: None,
    })
}

// resolved.server_name or resolved.name, with Python's empty string counting as absent.
fn display_name(server: &MCPServer) -> &str {
    server
        .fields
        .server_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(&server.fields.name)
}

fn issuer(request_base_url: &str, issuer_path: Option<&str>, server_name: Option<&str>) -> String {
    match (issuer_path, server_name) {
        (Some(path), _named) => format!("{request_base_url}/{path}"),
        (None, Some(name)) => format!("{request_base_url}/{name}"),
        (None, None) => request_base_url.to_owned(),
    }
}

fn endpoint(request_base_url: &str, server_name: Option<&str>, tail: &str) -> String {
    server_name.map_or_else(
        || format!("{request_base_url}/{tail}"),
        |name| format!("{request_base_url}/{name}/{tail}"),
    )
}

// The server lookup and the RFC 8414 document; openid_configuration also reads the base URL.
#[rustfmt::skip]
fn resolve_document<'call, Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    root: &'call OauthRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>,
    snapshot: &'call RequestParts,
    name: Option<&'call str>,
    issuer_path: Option<&'call str>,
) -> BoxFuture<'call, Result<(String, AsMetadata), DiscoveryError>>
where
    Flows: OauthFlows,
    Signer: Sync,
    Guard: Sync,
    Reload: Sync,
    Mint: Sync,
    Subject: Sync,
    Context: Sync,
    Auth: Sync,
{
    Box::pin(async move {
        let base_url = root.flows.request_base_url(snapshot);
        let client_ip = snapshot.client_ip.as_deref();
        let server = match name {
            Some(lookup) => server_by_name_or_id(&root.registry, lookup, client_ip).await,
            None => single_oauth2_server(&root.registry, client_ip).await,
        };
        let metadata = authorization_server_response(&base_url, name, issuer_path, server.as_ref())?;
        Ok((base_url, metadata))
    })
}

#[rustfmt::skip]
pub(crate) fn authorization_server_document<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    State(root): RootState<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>,
    Extension(kind): Extension<DocumentKind>,
    Path(name): Path<String>,
    request: Request,
) -> BoxFuture<'static, Response>
where
    Flows: OauthFlows + 'static,
    Signer: JwtSigner + 'static,
    Guard: ClaimBackend + 'static,
    Reload: ReloadUser + 'static,
    Mint: MintProxyCredential + 'static,
    Subject: ExchangeSubjectToken<Context> + Send + Sync + 'static,
    Context: Send + Sync + 'static,
    Auth: RouteAuth + 'static,
{
    Box::pin(async move {
        let (parts, _body) = request.into_parts();
        let snapshot = trusted_snapshot(&root.trusted_network, &parts);
        let issuer_path = match kind {
            DocumentKind::Named => None,
            DocumentKind::Standard => Some(format!("mcp/{name}")),
            DocumentKind::Legacy => Some(format!("{name}/mcp")),
        };
        match resolve_document(&root, &snapshot, Some(&name), issuer_path.as_deref()).await {
            Ok((_base_url, metadata)) => Json(metadata).into_response(),
            Err(failure) => failure.into_response(),
        }
    })
}
