use async_trait::async_trait;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;

use crate::auth_model_lists::lists::dedup_first;
use crate::auth_user_lookup::error::UserLookupError;
use crate::resolved_key::auth::UserAPIKeyAuth;

mod user_lookup;

mod tests;

// the one read the resolver makes: whether a database exists, and a user's team list
#[async_trait]
pub trait UiSessionTeams: Send + Sync {
    fn has_database(&self) -> bool;
    async fn user_teams(
        &self,
        user_id: &str,
        fresh: bool,
    ) -> Result<Option<Vec<String>>, UserLookupError>;
}

// ui_session_utils.py's is_ui_session_credential: the dashboard team plus a signed-in user
#[must_use]
pub fn is_ui_session_credential(auth: &UserAPIKeyAuth) -> bool {
    auth.view.token.team_id.as_deref() == Some(UI_TEAM_ID)
        && auth
            .view
            .token
            .user_id
            .as_deref()
            .is_some_and(|user_id| !user_id.is_empty())
}

pub async fn resolve_ui_session_team_ids<T>(auth: &UserAPIKeyAuth, teams: &T) -> Vec<String>
where
    T: UiSessionTeams + ?Sized,
{
    if !is_ui_session_credential(auth) {
        return Vec::new();
    }
    let Some(user_id) = auth.view.token.user_id.as_deref() else {
        return Vec::new();
    };
    if !teams.has_database() {
        tracing::debug!("Cannot resolve UI session team ids without DB access");
        return Vec::new();
    }
    match teams
        .user_teams(user_id, auth.extra.requires_fresh_policy)
        .await
    {
        // LiteLLM appends each nonempty team once, in the order the user row lists it
        Ok(Some(rows)) => dedup_first(
            rows.into_iter()
                .filter(|team_id| !team_id.is_empty())
                .collect(),
        ),
        Ok(None) => Vec::new(),
        Err(error) => {
            tracing::warn!(
                error = %error,
                "Failed to load teams for UI session token user."
            );
            Vec::new()
        }
    }
}
