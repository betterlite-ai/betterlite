use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, TryFromFloatSecsError};

use betterlite_db::mcp_stored_contracts::MCPAuth;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use super::PreviewRequest;
use super::record::preview_server;
use super::timeouts::Timeouts;
use super::token_store::PresentedToken;
use crate::credential_contracts::errors::CredError;
use crate::credentials::AuthValue;
use crate::outbound_credentials::adapter::to_server_spec;
use crate::outbound_credentials::collaborators::OAuthToken;
use crate::outbound_credentials::resolver::{Collaborators, UpstreamCredentialProvider};
use crate::server_record::MCPServer;

pub type Headers = BTreeMap<String, SecretString>;

pub struct PreparedPreview {
    pub server: MCPServer,
    pub mcp_auth_header: Option<AuthValue>,
    pub extra_headers: Headers,
    // B8460 builds the stdio environment from these safe request headers and the submitted server.
    pub raw_headers: Headers,
    pub cred_provider: Option<UpstreamCredentialProvider>,
}

#[derive(Debug, Error)]
pub enum PrepareError {
    #[error("could not construct preview server")]
    Json(#[from] serde_json::Error),
    #[error("invalid preview timeout")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error("invalid preview credentials")]
    Credential(#[from] CredError),
}

pub fn prepare_client(request: PreviewRequest) -> Result<PreparedPreview, PrepareError> {
    let server = preview_server(&request.server)?;
    let mut extra_headers = if server.has_client_credentials() {
        Headers::new()
    } else {
        request.oauth2_headers
    };
    let cred_provider = presented_provider(&server, &extra_headers)?;
    if cred_provider.is_some() {
        extra_headers.clear();
    }
    if let Some(statics) = &request.server.static_headers {
        extra_headers.extend(
            statics
                .iter()
                .map(|(name, value)| (name.clone(), SecretString::from(value.clone()))),
        );
    }
    Ok(PreparedPreview {
        server,
        mcp_auth_header: request.mcp_auth_header,
        extra_headers,
        raw_headers: request.raw_headers,
        cred_provider,
    })
}

fn presented_provider(
    server: &MCPServer,
    headers: &Headers,
) -> Result<Option<UpstreamCredentialProvider>, PrepareError> {
    if server.fields.auth_type != Some(MCPAuth::Oauth2) {
        return Ok(None);
    }
    let Some(authorization) = headers.get("Authorization") else {
        return Ok(None);
    };
    if to_server_spec(server)?.is_none() {
        return Ok(None);
    }
    let exposed = authorization.expose_secret();
    let bare = match exposed.split_at_checked(7) {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer ") => token,
        Some(_) | None => exposed,
    };
    let store = PresentedToken {
        token: OAuthToken {
            access_token: SecretString::from(bare),
            expires_at: None,
            scopes: Vec::new(),
        },
    };
    Ok(Some(UpstreamCredentialProvider {
        collaborators: Collaborators::default().with_oauth_token_store(Arc::new(store)),
    }))
}

pub(super) fn prepare_request(
    request: PreviewRequest,
    timeouts: Timeouts,
) -> Result<(PreparedPreview, Duration), PrepareError> {
    let client_timeout = request
        .server
        .timeout
        .map(Duration::try_from_secs_f64)
        .transpose()?
        .unwrap_or(timeouts.client);
    Ok((prepare_client(request)?, client_timeout))
}
