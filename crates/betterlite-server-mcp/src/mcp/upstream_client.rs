mod assembly;
pub mod callbacks;
pub mod environment;
mod operations;
pub mod ports;
pub mod resolution;
mod session;
pub mod stdio;
mod tests;

use self::environment::UserEnvironment;
use self::ports::{AwsSigner, CallbackFactory, Discovery};
use crate::mcp::oauth_caches::{MCPOAuth2TokenCache, error::OAuthCacheError};
use crate::mcp::upstream_auth::{AuthError, Headers, RawHeaders};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_db::mcp_stored_contracts::MCPUpstreamProtocol;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_http::mcp_sigv4::error::McpSigV4Error;
use betterlite_mcp::client::sessions::client::SessionSettings;
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_mcp::credentials::{AuthValue, McpClient};
use betterlite_mcp::discovery_slots::error::DiscoveryUnavailable;
use betterlite_mcp::outbound_credentials::resolver::UpstreamCredentialProvider;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::errors::HttpException;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, TryFromFloatSecsError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("{0}")]
    Forbidden(String),
    #[error("upstream authentication failed")]
    Credential {
        response: HttpException,
        #[source]
        source: Box<CredError>,
    },
    #[error(transparent)]
    Discovery(#[from] DiscoveryUnavailable),
    #[error(transparent)]
    Legacy(#[from] OAuthCacheError),
    #[error(transparent)]
    Admission(#[from] AuthError),
    #[error("invalid MCP client timeout")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error(transparent)]
    Aws(#[from] McpSigV4Error),
    #[error("could not read caller identity")]
    Identity(#[from] serde_json::Error),
}

pub struct Services {
    pub credentials: UpstreamCredentialProvider,
    pub discovery: Box<dyn Discovery>,
    pub legacy: Arc<MCPOAuth2TokenCache>,
    pub callbacks: Box<dyn CallbackFactory>,
    pub signer: Arc<JwtSignerSlot>,
    pub aws: Box<dyn AwsSigner>,
}

pub struct Settings {
    pub stdio: StdioPolicy,
    pub npm_cache_dir: String,
    pub timeout: Duration,
    pub environment: BTreeMap<String, String>,
    pub tls: TlsPolicy,
    pub client_version: String,
    pub scalar_root_path: String,
    pub proxy_base_url: Option<String>,
}

pub struct Caller<'call> {
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
    pub root_path: &'call str,
}

pub struct ClientRequest<'call> {
    pub server: &'call MCPServer,
    pub mcp_auth_header: Option<&'call AuthValue>,
    pub extra_headers: Headers,
    pub stdio_env: Option<Headers>,
    pub subject_token: Option<SecretString>,
    pub caller: Caller<'call>,
    pub protocol_override: Option<MCPUpstreamProtocol>,
}

pub struct PreparedClient {
    pub auth: McpClient,
    pub settings: SessionSettings,
}

pub struct UpstreamClients {
    pub services: Services,
    pub settings: Settings,
    pub environment: UserEnvironment,
}

impl ClientError {
    #[must_use]
    pub fn response(&self) -> HttpException {
        let status_code = match self {
            Self::Credential { response, .. } => return response.clone(),
            Self::Forbidden(_) => 403,
            Self::Discovery(_) => 503,
            Self::Timeout(_) => 400,
            Self::Legacy(_) | Self::Admission(_) | Self::Aws(_) | Self::Identity(_) => 500,
        };
        HttpException {
            status_code,
            detail: self.to_string(),
            headers: BTreeMap::new(),
        }
    }
}
