use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_db::postgres_store::errors::DbError;

use crate::ui_settings_state::cache::UiSettingsReadError;

// The explicit 403s _resolve_org_filter_for_user_search and _resolve_team_org_filter raise.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScopeRejection {
    #[error(
        "scope_user_search_to_org is enabled. Only proxy admins, organization admins, or team admins can search users."
    )]
    OnlyAdmins,
    #[error("scope_user_search_to_org is enabled but team '{team_id}' was not found.")]
    TeamNotFound { team_id: String },
    #[error(
        "scope_user_search_to_org is enabled. You must be an admin of this team to search users."
    )]
    TeamAdminRequired,
    #[error(
        "scope_user_search_to_org is enabled and this team is not part of an organization. Contact your proxy admin to adjust this setting."
    )]
    TeamNotInOrganization,
}

// Everything ui_view_users' body can fail with before its own except clauses decide the answer.
#[derive(Debug, thiserror::Error)]
pub enum UserSearchError {
    // the check before the try block: HTTPException(500, detail={"error": "No db connected"})
    #[error("No db connected")]
    DatabaseNotConnected,
    #[error(transparent)]
    Settings(#[from] UiSettingsReadError),
    // the one setting this route reads has a declared boolean type
    #[error("scope_user_search_to_org must be a boolean")]
    SettingsFlag,
    #[error(transparent)]
    Scope(#[from] ScopeRejection),
    #[error(transparent)]
    User(#[from] UserLookupError),
    #[error(transparent)]
    Team(#[from] TeamLookupError),
    #[error(transparent)]
    Search(#[from] DbError),
}
