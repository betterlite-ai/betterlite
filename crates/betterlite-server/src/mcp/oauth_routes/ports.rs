use std::error::Error as StdError;
use std::fmt;
use std::future::Future;

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use serde_json::Number;
use thiserror::Error;

use crate::mcp::oauth_sessions::SessionError;
use crate::mcp::oauth_sessions::store::SessionStore;

#[derive(Clone, Debug)]
pub struct RequestParts {
    pub method: String,
    pub uri: Uri,
    pub headers: HeaderMap,
    pub client_ip: Option<String>,
}

// A DCR client minted for one authorize round trip; B7531 owns the shape, including its secret.
pub type EphemeralDcrClient = crate::mcp::dcr_flows::mint::EphemeralDcrClient;

#[derive(Clone, Debug)]
pub struct SealedCode {
    pub upstream_code: String,
    pub client_id: Option<String>,
    pub client_secret: Option<SecretString>,
    pub token_endpoint_auth_method: Option<String>,
}

pub struct AuthorizeArgs<'flow> {
    pub request: &'flow RequestParts,
    pub server: &'flow MCPServer,
    pub client_id: &'flow str,
    pub redirect_uri: &'flow str,
    pub state: &'flow str,
    pub code_challenge: Option<&'flow str>,
    pub code_challenge_method: Option<&'flow str>,
    pub response_type: Option<&'flow str>,
    pub scope: Option<&'flow str>,
    pub ephemeral_dcr_client: Option<&'flow EphemeralDcrClient>,
}

pub struct TokenArgs<'flow> {
    pub request: &'flow RequestParts,
    pub server: &'flow MCPServer,
    pub grant_type: &'flow str,
    pub code: Option<&'flow str>,
    pub redirect_uri: Option<&'flow str>,
    pub client_id: &'flow str,
    pub client_secret: Option<&'flow SecretString>,
    pub code_verifier: Option<&'flow str>,
    pub refresh_token: Option<&'flow str>,
    pub scope: Option<&'flow str>,
    // ast-grep-ignore: no-long-names - LiteLLM's keyword name, and B7321 implements the port by it
    pub client_token_endpoint_auth_method: Option<&'flow str>,
}

pub struct RegisterArgs<'flow> {
    pub request: &'flow RequestParts,
    pub server: &'flow MCPServer,
    pub client_name: Option<&'flow str>,
    pub grant_types: Option<&'flow [JsonValue]>,
    pub response_types: Option<&'flow [JsonValue]>,
    pub token_endpoint_auth_method: Option<&'flow str>,
    pub fallback_client_id: &'flow str,
    pub persist_credentials: bool,
    pub client_redirect_uris: Option<&'flow [String]>,
}

pub struct ResolveArgs<'flow> {
    pub request: &'flow RequestParts,
    pub server: &'flow MCPServer,
    pub code_challenge: Option<&'flow str>,
    pub code_challenge_method: Option<&'flow str>,
    pub redirect_uri: &'flow str,
}

#[derive(Clone)]
pub enum FlowBody {
    Json(Json),
    Token(Box<TokenReplyBody>),
    Redirect,
}

// A JSON body or a token reply can carry bearer tokens, so Debug shows the shape and never a value.
impl fmt::Debug for FlowBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(_body) => formatter.write_str("Json(<redacted>)"),
            Self::Token(_body) => formatter.write_str("Token(<redacted>)"),
            Self::Redirect => formatter.write_str("Redirect"),
        }
    }
}

// The RFC 6749 section 5.1 reply; the two bearer values leave SecretString only in TokenReplyWire.
#[derive(Clone, Debug, Serialize)]
#[serde(into = "TokenReplyWire")]
pub struct TokenReplyBody {
    pub(crate) access_token: SecretString,
    pub(crate) token_type: String,
    pub(crate) expires_in: Option<ReplyExpiresIn>,
    pub(crate) refresh_token: Option<SecretString>,
    pub(crate) scope: Option<String>,
}

// expires_in echoed with the JSON type it arrived in, as LiteLLM copies it from the upstream body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub(crate) enum ReplyExpiresIn {
    Flag(bool),
    Text(String),
    Number(Number),
}

// The wire form serde writes; it derives no Debug so a token cannot reach a log line through it.
#[derive(Serialize)]
struct TokenReplyWire {
    access_token: String,
    token_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_in: Option<ReplyExpiresIn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
}

impl From<TokenReplyBody> for TokenReplyWire {
    fn from(body: TokenReplyBody) -> Self {
        Self {
            access_token: body.access_token.expose_secret().to_owned(),
            token_type: body.token_type,
            expires_in: body.expires_in,
            refresh_token: body
                .refresh_token
                .as_ref()
                .map(ExposeSecret::expose_secret)
                .map(str::to_owned),
            scope: body.scope,
        }
    }
}

#[derive(Clone)]
pub struct FlowReply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: FlowBody,
}

// A Location or Set-Cookie header can carry a grant, so Debug names the headers and omits their values.
impl fmt::Debug for FlowReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FlowReply")
            .field("status", &self.status)
            .field("header_names", &self.headers.keys().collect::<Vec<_>>())
            .field("body", &self.body)
            .finish()
    }
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("the upstream OAuth flow failed with status {status}")]
pub struct FlowError {
    pub status: StatusCode,
    pub detail: Json,
}

pub trait OauthFlows: Send + Sync {
    fn resolve_ephemeral_dcr_client(
        &self,
        args: ResolveArgs<'_>,
    ) -> impl Future<Output = Result<Option<EphemeralDcrClient>, FlowError>> + Send;

    fn authorize_with_server(
        &self,
        args: AuthorizeArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send;

    fn exchange_token_with_server(
        &self,
        args: TokenArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send;

    fn register_client_with_server(
        &self,
        args: RegisterArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send;

    fn redeem_passthrough_code(
        &self,
        code: Option<&str>,
        server: &MCPServer,
        code_verifier: Option<&str>,
    ) -> Result<Option<SealedCode>, FlowError>;

    fn client_supplied_redirect_uris(&self, value: Option<&JsonValue>) -> Option<Vec<String>>;

    fn request_base_url(&self, request: &RequestParts) -> String;
}

pub trait RouteAuth: Send + Sync {
    fn authenticate(
        &self,
        request: &RequestParts,
        api_key: &str,
        request_data: &RequestData,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AuthFailure>> + Send;
}

pub trait SessionLookup: Send + Sync {
    type Error: IntoResponse + StdError + Send + Sync + 'static;

    fn lookup_temporary_server(
        &self,
        server_id: &str,
        auth: &UserAPIKeyAuth,
        client_ip: Option<&str>,
        registry: &SharedRegistry,
    ) -> impl Future<Output = Result<MCPServer, Self::Error>> + Send;
}

impl<Access> SessionLookup for SessionStore<Access>
where
    Access: ServerAccessCheck,
{
    type Error = SessionError<Access::Error>;

    fn lookup_temporary_server(
        &self,
        server_id: &str,
        auth: &UserAPIKeyAuth,
        client_ip: Option<&str>,
        registry: &SharedRegistry,
    ) -> impl Future<Output = Result<MCPServer, Self::Error>> + Send {
        Self::cached_temporary_server_or_404(self, server_id, auth, client_ip, registry)
    }
}

mod tests;
