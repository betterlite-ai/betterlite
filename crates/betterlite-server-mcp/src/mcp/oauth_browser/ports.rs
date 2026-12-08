use std::future::Future;

use axum::http::StatusCode;
use betterlite_db::mcp_user_credentials::types::OAuthCredentialPayload;
use betterlite_models::decisions::Json;
use thiserror::Error;

use crate::mcp::oauth_routes::ports::RequestParts;

pub trait SessionReader: Send + Sync {
    fn session_user_id(&self, parts: &RequestParts) -> impl Future<Output = Option<String>> + Send;
}

// LiteLLM raises HTTPException(status, detail) here, and the detail is an object for an untrusted origin
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustRejection {
    pub status: StatusCode,
    pub detail: Json,
}

pub trait RedirectTrust: Send + Sync {
    fn validate(&self, parts: &RequestParts, redirect_uri: &str) -> Result<(), TrustRejection>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum ReadFailure {
    #[error("no database is configured")]
    NoDatabase,
    #[error("the credential read failed")]
    Failed,
}

pub trait CredentialRead: Send + Sync {
    fn credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, ReadFailure>> + Send;
}

mod tests;
