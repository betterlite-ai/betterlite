use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use secrecy::ExposeSecret as _;

use super::error::{StoreError, UiSessionError};
use super::ports::{SessionArchive, SessionEviction, UiSessionRows};
use super::session_kind::CallerFields;

// The three post-commit collaborators revoke_ui_session_keys reaches, each optional so a missing
// database or an unwired cache is the same silent no-op LiteLLM's globals give it.
pub struct Revocation<'a> {
    pub sessions: Option<&'a dyn UiSessionRows>,
    pub archive: Option<&'a dyn SessionArchive>,
    pub eviction: Option<&'a dyn SessionEviction>,
}

// revoke_ui_session_keys: best effort after the password write, so every failure logs and answers zero.
pub async fn revoke_ui_session_keys(
    revocation: &Revocation<'_>,
    caller: &UserAPIKeyAuth,
    user_id: &str,
    keep_hashed_token: Option<&str>,
    litellm_changed_by: Option<&str>,
) -> usize {
    let Some(sessions) = revocation.sessions else {
        return 0;
    };
    let attempt = Attempt {
        user_id,
        keep_hashed_token,
        litellm_changed_by,
    };
    match revoke_attempt(revocation, sessions, caller, &attempt).await {
        Ok(revoked) => {
            if revoked > 0 {
                tracing::info!(
                    "Revoked {revoked} UI session key(s) for user_id={user_id} after password change"
                );
            }
            revoked
        }
        Err(error) => {
            tracing::error!(
                "Failed to revoke UI session keys for user_id={user_id}; existing sessions remain valid until they expire: {error}"
            );
            0
        }
    }
}

struct Attempt<'a> {
    user_id: &'a str,
    keep_hashed_token: Option<&'a str>,
    litellm_changed_by: Option<&'a str>,
}

async fn revoke_attempt(
    revocation: &Revocation<'_>,
    sessions: &dyn UiSessionRows,
    caller: &UserAPIKeyAuth,
    attempt: &Attempt<'_>,
) -> Result<usize, UiSessionError> {
    let fields = CallerFields::from_auth(caller)?;
    // The null-token and kept-token filters run after the read, as LiteLLM filters the returned rows.
    let selected = selected_rows(
        sessions.sessions_for_user(attempt.user_id).await?,
        attempt.keep_hashed_token,
    );
    if selected.is_empty() {
        return Ok(0);
    }
    let tokens = tokens_of(&selected);
    let archive = revocation.archive.ok_or_else(|| {
        UiSessionError::Store(StoreError::without_source(
            "the UI session archive is not configured",
        ))
    })?;
    archive
        .archive(&selected, &fields.identity(), attempt.litellm_changed_by)
        .await?;
    sessions.delete_sessions(&tokens).await?;
    if let Some(eviction) = revocation.eviction {
        eviction.evict(&tokens).await?;
    }
    Ok(tokens.len())
}

fn selected_rows(
    rows: Vec<LiteLLMVerificationToken>,
    keep_hashed_token: Option<&str>,
) -> Vec<LiteLLMVerificationToken> {
    rows.into_iter()
        .filter(|row| {
            let Some(token) = row.token.as_ref() else {
                return false;
            };
            Some(token.expose_secret().as_str()) != keep_hashed_token
        })
        .collect()
}

fn tokens_of(rows: &[LiteLLMVerificationToken]) -> Vec<String> {
    rows.iter()
        .filter_map(|row| {
            row.token
                .as_ref()
                .map(|token| token.expose_secret().to_owned())
        })
        .collect()
}
