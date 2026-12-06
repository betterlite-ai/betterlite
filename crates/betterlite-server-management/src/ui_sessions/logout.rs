use std::slice::from_ref;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use chrono::{DateTime, Utc};
use secrecy::ExposeSecret as _;

use super::error::{StoreError, UiSessionError};
use super::ports::{SessionArchive, SessionEviction, UiSessionRows};
use super::session_kind::CallerFields;

pub struct Logout<'deps> {
    pub sessions: Option<&'deps dyn UiSessionRows>,
    pub archive: Option<&'deps dyn SessionArchive>,
    pub eviction: Option<&'deps dyn SessionEviction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogoutOutcome {
    pub message: &'static str,
    pub revoked: bool,
}

const REVOKED: &str = "Session revoked.";
const ALREADY_REVOKED: &str = "Session already revoked.";

// POST /session/logout: unlike revocation this has no catch, so a failing stage keeps the effects of the stages before it and answers the outer 500 (or B731's 503).
pub async fn logout(
    logout: &Logout<'_>,
    caller: &UserAPIKeyAuth,
) -> Result<LogoutOutcome, UiSessionError> {
    let Some(sessions) = logout.sessions else {
        return Err(UiSessionError::DatabaseNotConnected);
    };
    let fields = CallerFields::from_auth(caller)?;
    if fields.team_id.as_deref() != Some(UI_TEAM_ID) {
        return Err(UiSessionError::NotUiSession);
    }
    let Some(hashed_token) = fields
        .token
        .as_ref()
        .map(|token| token.expose_secret().to_owned())
    else {
        return Ok(LogoutOutcome {
            message: ALREADY_REVOKED,
            revoked: false,
        });
    };
    let Some(row) = sessions.find_session(&hashed_token).await? else {
        // A missing row is already revoked, but its cached object still has to go.
        if let Some(eviction) = logout.eviction {
            eviction.evict(from_ref(&hashed_token)).await?;
        }
        return Ok(LogoutOutcome {
            message: ALREADY_REVOKED,
            revoked: false,
        });
    };
    clear_existing_session(logout, sessions, &fields, &hashed_token, &row).await?;
    Ok(LogoutOutcome {
        message: REVOKED,
        revoked: true,
    })
}

async fn clear_existing_session(
    logout: &Logout<'_>,
    sessions: &dyn UiSessionRows,
    fields: &CallerFields,
    hashed_token: &str,
    row: &LiteLLMVerificationToken,
) -> Result<(), UiSessionError> {
    let archive = logout.archive.ok_or_else(|| {
        UiSessionError::from(StoreError::without_source(
            "the UI session archive is not configured",
        ))
    })?;
    archive
        .archive(from_ref(row), &fields.identity(), None)
        .await?;
    sessions.delete_sessions(&[hashed_token.to_owned()]).await?;
    if let Some(eviction) = logout.eviction {
        eviction.evict(&[hashed_token.to_owned()]).await?;
    }
    Ok(())
}

// Starlette's delete_cookie passes expires=0, which CPython's cookie writer renders as the request clock, so the header carries that time.
#[must_use]
pub fn clear_session_cookie(at: DateTime<Utc>) -> String {
    let expires = at.format("%a, %d %b %Y %H:%M:%S GMT");
    format!("token=\"\"; expires={expires}; Max-Age=0; Path=/; SameSite=lax")
}
