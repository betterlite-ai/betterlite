use betterlite_auth::auth_identity::records::Principal;
use serde::Serialize;

pub mod answer;
pub mod error;
pub mod outage;
pub mod ports;
pub mod postgres;
pub mod scope;
pub mod search;
mod tests;

use crate::team_lists::params::{DEFAULT_PAGE, UI_DEFAULT_PAGE_SIZE};
use error::UserSearchError;
use ports::{ScopeSearch, ScopeSettings, ScopeTeams, ScopeUsers};

// ui_view_users' query, after FastAPI's defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchParams {
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub search: Option<String>,
    pub team_id: Option<String>,
    pub page: i64,
    pub page_size: i64,
}

impl Default for SearchParams {
    fn default() -> Self {
        Self {
            user_id: None,
            user_email: None,
            search: None,
            team_id: None,
            page: DEFAULT_PAGE,
            page_size: UI_DEFAULT_PAGE_SIZE,
        }
    }
}

// The collaborators ui_view_users reaches, as its body sees them.
pub struct SearchDeps<'deps> {
    pub database_connected: bool,
    pub settings: &'deps dyn ScopeSettings,
    pub users: &'deps dyn ScopeUsers,
    pub teams: &'deps dyn ScopeTeams,
    pub search: &'deps dyn ScopeSearch,
}

// LiteLLM_UserTableFiltered: the two fields the UI reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FilteredUser {
    pub user_id: String,
    pub user_email: Option<String>,
}

// ui_view_users' body: reject before the try, scope, then one page read.
pub async fn ui_search(
    deps: &SearchDeps<'_>,
    principal: &Principal,
    params: &SearchParams,
) -> Result<Vec<FilteredUser>, UserSearchError> {
    if !deps.database_connected {
        return Err(UserSearchError::DatabaseNotConnected);
    }
    let organization_ids = scope::resolve_scope(deps, principal, params).await?;
    let query = search::UserQuery::from_params(params, organization_ids);
    deps.search
        .find_users(&query)
        .await
        .map_err(UserSearchError::from)
}
