use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_rows::team::TeamBase;

use super::FilteredUser;
use super::search::UserQuery;
use crate::ui_settings_state::cache::UiSettingsReadError;

// One LiteLLM_OrganizationMembership row, as caller_user.organization_memberships carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeMembership {
    pub organization_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeUser {
    pub memberships: Vec<ScopeMembership>,
}

// get_ui_settings_cached, which the flag read goes through.
#[async_trait]
pub trait ScopeSettings: Send + Sync {
    async fn ui_settings(&self) -> Result<UiSettingsDict, UiSettingsReadError>;
}

// get_user_object with user_id_upsert=False, whose ValueError callers swallow.
#[async_trait]
pub trait ScopeUsers: Send + Sync {
    async fn get_user(&self, user_id: &str) -> Result<Option<ScopeUser>, UserLookupError>;
}

// get_team_object: a non-HTTP failure from here propagates out of the route's try block.
#[async_trait]
pub trait ScopeTeams: Send + Sync {
    async fn get_team(&self, team_id: &str) -> Result<TeamBase<String>, TeamLookupError>;
}

// _user_table(prisma_client).find_many, reduced to the projection the response validates.
#[async_trait]
pub trait ScopeSearch: Send + Sync {
    async fn find_users(&self, query: &UserQuery) -> Result<Vec<FilteredUser>, DbError>;
}
