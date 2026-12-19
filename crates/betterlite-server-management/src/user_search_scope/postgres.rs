use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::TeamBase;
use tokio_postgres::types::ToSql;

use super::FilteredUser;
use super::ports::{
    ScopeMembership, ScopeSearch, ScopeSettings, ScopeTeams, ScopeUser, ScopeUsers,
};
use super::search::UserQuery;
use crate::ui_settings_state::cache::{UiSettingsReadError, get_ui_settings_cached};
use crate::ui_settings_state::repository::UiSettingsRepository;

// get_ui_settings_cached over the store's row, with the process-wide dual cache in front of it.
pub struct CachedScopeSettings<'cache, Memory: MemoryCacheOps> {
    pub cache: &'cache DualCache<Memory>,
    pub repository: Option<&'cache dyn UiSettingsRepository>,
}

#[async_trait]
impl<Memory> ScopeSettings for CachedScopeSettings<'_, Memory>
where
    Memory: MemoryCacheOps + Send + Sync,
{
    async fn ui_settings(&self) -> Result<UiSettingsDict, UiSettingsReadError> {
        get_ui_settings_cached(self.cache, self.repository).await
    }
}

// get_user_object(user_id=..., user_id_upsert=False), with memberships included.
pub struct LookupScopeUsers<'lookup> {
    pub lookup: Option<&'lookup UserLookup>,
}

#[async_trait]
impl ScopeUsers for LookupScopeUsers<'_> {
    async fn get_user(&self, user_id: &str) -> Result<Option<ScopeUser>, UserLookupError> {
        let Some(lookup) = self.lookup else {
            return Err(UserLookupError::NoDatabase);
        };
        let request = UserLookupRequest {
            user_id: Some(user_id),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: false,
            check_db_only: None,
        };
        lookup
            .get_user_object(request)
            .await
            .map(|found| found.map(scope_user))
    }
}

pub(crate) fn scope_user(user: LiteLLMUserTable) -> ScopeUser {
    let memberships = user
        .organization_memberships
        .unwrap_or_default()
        .into_iter()
        .map(|membership| ScopeMembership {
            organization_id: membership.organization_id,
        })
        .collect();
    ScopeUser { memberships }
}

// get_team_object(team_id=...): the cache first, then the database, without an upsert.
pub struct LookupScopeTeams<'lookup> {
    pub lookup: Option<&'lookup TeamLookup>,
}

#[async_trait]
impl ScopeTeams for LookupScopeTeams<'_> {
    async fn get_team(&self, team_id: &str) -> Result<TeamBase<String>, TeamLookupError> {
        let Some(lookup) = self.lookup else {
            return Err(TeamLookupError::NoDatabase);
        };
        let request = TeamRequest {
            team_id,
            source: TeamSource::CacheThenDatabase,
            team_id_upsert: false,
        };
        get_team_object(lookup, request)
            .await
            .map(|team| team.team.fields.base)
    }
}

// _user_table(prisma_client).find_many(where, skip, take, order={"created_at": "desc"}).
pub struct PostgresScopeSearch<'store> {
    pub store: Option<&'store PostgresStore>,
}

#[async_trait]
impl ScopeSearch for PostgresScopeSearch<'_> {
    async fn find_users(&self, query: &UserQuery) -> Result<Vec<FilteredUser>, DbError> {
        let Some(store) = self.store else {
            return Err(DbError::NoDbConnected);
        };
        let rendered = query.rendered_sql();
        let client = store.session().await?;
        let mut params: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(rendered.params.len());
        for value in &rendered.params {
            params.push(value.bind());
        }
        let rows = client
            .query(rendered.sql.as_str(), &params)
            .await
            .map_err(backend::<Infallible>)?;
        let mut users = Vec::with_capacity(rows.len());
        for row in &rows {
            let user_id: String = row.try_get(0_usize).map_err(backend::<Infallible>)?;
            let user_email: Option<String> = row.try_get(1_usize).map_err(backend::<Infallible>)?;
            users.push(FilteredUser {
                user_id,
                user_email,
            });
        }
        Ok(users)
    }
}
