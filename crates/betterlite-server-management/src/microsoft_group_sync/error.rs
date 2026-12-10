use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_http::error::HttpError;
use betterlite_http::url_policy::error::UrlPolicyError;
use http::header::InvalidHeaderValue;
use thiserror::Error;

use crate::team_create::error::TeamCreateError;
use crate::team_request_contracts::TeamContractError;

#[derive(Debug, Error)]
pub enum GraphSyncError {
    #[error("a Microsoft Graph page is not valid JSON: {0}")]
    Decode(#[source] serde_json::Error),
    #[error("a Microsoft Graph page is not a JSON object")]
    PageNotAnObject,
    #[error("a team request document could not be encoded: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("a Microsoft Graph request header is invalid: {0}")]
    Header(#[source] InvalidHeaderValue),
    #[error("the Microsoft Graph follow-up URL is not on the configured origin: {0}")]
    Origin(#[from] UrlPolicyError),
    #[error("a Microsoft Graph request failed: {0}")]
    Transport(#[source] HttpError),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Team(#[from] TeamCreateError),
    #[error(transparent)]
    Request(#[from] TeamContractError),
    #[error("a serialized team request is not a JSON object")]
    NotAnObject,
    #[error("the proxy has no database client, so Microsoft SSO teams cannot be created")]
    NoDatabase,
}
