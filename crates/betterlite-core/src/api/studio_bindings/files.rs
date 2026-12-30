use betterlite_http::url_policy::base::ConfiguredBase;
use betterlite_http::url_policy::error::UrlPolicyError;
use betterlite_http::url_policy::origin::assert_same_origin;
use http::HeaderMap;
use thiserror::Error;
use url::Url;

use crate::api::file_http_upload::decoder::upload_url_from_headers;

mod tests;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("Missing X-Goog-Upload-URL in resumable upload response")]
    Missing,
    #[error("Invalid resumable upload URL")]
    Invalid(#[from] url::ParseError),
    #[error("Unexpected credentials in resumable upload URL")]
    Credentials,
    #[error("Disallowed resumable upload URL")]
    Policy(#[from] UrlPolicyError),
}

// Validate the same parsed URL the transport will send. The session URL is supplied by the upstream.
pub fn resumable_url(start: &Url, headers: &HeaderMap) -> Result<Url, SessionError> {
    let raw = upload_url_from_headers(headers).ok_or(SessionError::Missing)?;
    let target = ConfiguredBase::parse(Url::parse(&raw)?, "X-Goog-Upload-URL")?;
    if target.authorization.is_some() {
        return Err(SessionError::Credentials);
    }
    assert_same_origin(target.url.as_str(), start.as_str())?;
    Ok(target.url)
}
