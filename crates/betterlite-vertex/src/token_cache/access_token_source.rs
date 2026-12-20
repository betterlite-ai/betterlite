use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::realtime_connect::token::{
    ResolvedVertexToken, VertexAccessTokenSource, VertexTokenError, VertexTokenFuture,
};
use betterlite_models::decisions::Json;

use super::CredentialCache;
use super::error::CredentialCacheError;
use super::probe::AccessToken;

// LiteLLM's _ensure_access_token_async hands the request's credentials value to VertexBase.get_access_token
pub fn configured_credentials(
    credentials: Option<&Json>,
) -> Result<Option<ConfiguredCredentials>, VertexTokenError> {
    let text = match credentials {
        None => return Ok(None),
        Some(Json::Text(text)) => text.clone(),
        Some(document) => serde_json::to_string(document).map_err(|source| VertexTokenError {
            message: source.to_string(),
        })?,
    };
    ConfiguredCredentials::from_text(text)
        .map(Some)
        .map_err(|source| VertexTokenError {
            message: source.to_string(),
        })
}

// the token and resolved project a Vertex session takes, and the failure text it reports
pub fn resolved_vertex_token(
    result: Result<AccessToken, CredentialCacheError>,
) -> Result<ResolvedVertexToken, VertexTokenError> {
    match result {
        Ok(access) => Ok((access.token, access.project)),
        Err(error) => Err(VertexTokenError {
            message: error.to_string(),
        }),
    }
}

impl VertexAccessTokenSource for CredentialCache {
    type Error = VertexTokenError;

    fn resolve<'source>(
        &'source self,
        credentials: Option<&'source Json>,
        project_id: Option<&'source str>,
    ) -> VertexTokenFuture<'source> {
        Box::pin(async move {
            let configured = configured_credentials(credentials)?;
            resolved_vertex_token(self.get_access_token(configured.as_ref(), project_id).await)
        })
    }
}

mod tests;
