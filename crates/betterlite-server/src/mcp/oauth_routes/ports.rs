use std::error::Error as StdError;
use std::future::Future;

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use secrecy::SecretString;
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

#[derive(Clone, Debug)]
pub struct EphemeralDcrClient {
    pub client_id: String,
}

#[derive(Clone, Debug)]
pub struct SealedCode {
    pub upstream_code: String,
    pub client_id: Option<String>,
    pub client_secret: Option<SecretString>,
    pub token_endpoint_auth_method: Option<String>,
}

pub struct AuthorizeArgs<'a> {
    pub request: &'a RequestParts,
    pub server: &'a MCPServer,
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub state: &'a str,
    pub code_challenge: Option<&'a str>,
    pub code_challenge_method: Option<&'a str>,
    pub response_type: Option<&'a str>,
    pub scope: Option<&'a str>,
    pub ephemeral_dcr_client: Option<&'a EphemeralDcrClient>,
}

pub struct TokenArgs<'a> {
    pub request: &'a RequestParts,
    pub server: &'a MCPServer,
    pub grant_type: &'a str,
    pub code: Option<&'a str>,
    pub redirect_uri: Option<&'a str>,
    pub client_id: &'a str,
    pub client_secret: Option<&'a SecretString>,
    pub code_verifier: Option<&'a str>,
    pub refresh_token: Option<&'a str>,
    pub scope: Option<&'a str>,
    // ast-grep-ignore: no-long-names - LiteLLM's keyword name, and B7321 implements the port by it
    pub client_token_endpoint_auth_method: Option<&'a str>,
}

pub struct RegisterArgs<'a> {
    pub request: &'a RequestParts,
    pub server: &'a MCPServer,
    pub client_name: Option<&'a str>,
    pub grant_types: Option<&'a [JsonValue]>,
    pub response_types: Option<&'a [JsonValue]>,
    pub token_endpoint_auth_method: Option<&'a str>,
    pub fallback_client_id: &'a str,
    pub persist_credentials: bool,
    pub client_redirect_uris: Option<&'a [String]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowBody {
    Json(Json),
    Redirect,
}

#[derive(Clone, Debug)]
pub struct FlowReply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: FlowBody,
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
        request: &RequestParts,
        server: &MCPServer,
        code_challenge: Option<&str>,
        code_challenge_method: Option<&str>,
        redirect_uri: &str,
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

    fn cached_temporary_server_or_404(
        &self,
        server_id: &str,
        auth: &UserAPIKeyAuth,
        client_ip: Option<&str>,
        registry: &ServerRegistry,
    ) -> impl Future<Output = Result<MCPServer, Self::Error>> + Send;
}

impl<Access> SessionLookup for SessionStore<Access>
where
    Access: ServerAccessCheck,
{
    type Error = SessionError<Access::Error>;

    fn cached_temporary_server_or_404(
        &self,
        server_id: &str,
        auth: &UserAPIKeyAuth,
        client_ip: Option<&str>,
        registry: &ServerRegistry,
    ) -> impl Future<Output = Result<MCPServer, Self::Error>> + Send {
        SessionStore::<Access>::cached_temporary_server_or_404(
            self, server_id, auth, client_ip, registry,
        )
    }
}

#[cfg(test)]
mod tests;
