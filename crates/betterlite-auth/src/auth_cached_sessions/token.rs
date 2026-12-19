use betterlite_db::key_user_writes::hash::hash_token;
use secrecy::ExposeSecret as _;

use crate::auth_errors::conversion::AuthFailure;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::errors;
use super::request::{CachedSessionDependencies, CachedSessionRequest};

pub(super) async fn resolve(
    deps: &CachedSessionDependencies<'_>,
    request: &CachedSessionRequest<'_>,
) -> Result<Option<UserAPIKeyAuth>, Box<AuthFailure>> {
    let mut token = request.resolved_token.cloned();
    if token.is_none() {
        token = cached(deps, request).await;
    }
    if token.is_none() {
        token = blob(deps, request).await?;
    }
    refresh(deps, &mut token).await?;
    Ok(token)
}

async fn cached(
    deps: &CachedSessionDependencies<'_>,
    request: &CachedSessionRequest<'_>,
) -> Option<UserAPIKeyAuth> {
    let hashed = hash_token(request.api_key.expose_secret());
    match deps.tokens.cached_token(&hashed).await {
        Ok(mut token) => {
            token.extra.provenance.via_virtual_key = true;
            Some(token)
        }
        Err(error) => {
            tracing::debug!(error = %error, "api key not found in cache");
            None
        }
    }
}

async fn blob(
    deps: &CachedSessionDependencies<'_>,
    request: &CachedSessionRequest<'_>,
) -> Result<Option<UserAPIKeyAuth>, Box<AuthFailure>> {
    let presented = request.api_key.expose_secret();
    if presented.starts_with("sk-") || deps.ui_login == Some(false) {
        return Ok(None);
    }
    // the decrypted blob's secrets stay out of the message, unlike LiteLLM's text
    deps.tokens
        .blob_token(request.api_key)
        .await
        .map_err(|error| Box::new(errors::other(format!("Invalid hash key. Error: {error}"))))
}

// a session token's grants are reread before any role check, whether or not the database is reachable
async fn refresh(
    deps: &CachedSessionDependencies<'_>,
    token: &mut Option<UserAPIKeyAuth>,
) -> Result<(), Box<AuthFailure>> {
    let Some(current) = token.as_ref() else {
        return Ok(());
    };
    if !current.extra.is_session_token || !deps.has_database {
        return Ok(());
    }
    match deps.tokens.refreshed_session_token(current).await {
        Ok(refreshed) => {
            *token = Some(refreshed);
            Ok(())
        }
        Err(denial) => Err(Box::new(errors::denial_failure(&denial))),
    }
}
