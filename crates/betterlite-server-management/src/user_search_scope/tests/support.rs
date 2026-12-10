use std::io;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::auth_identity::errors::AuthError;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_user_lookup::error::{UserLookupError, UserReadFailure};
use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::DbError as DatabaseFault;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_rows::team::TeamBase;
use deadpool_postgres::PoolError;

use crate::team_lists::params::{DEFAULT_PAGE, UI_DEFAULT_PAGE_SIZE};
use crate::ui_settings_state::cache::UiSettingsReadError;
use crate::ui_settings_state::decode::StoredUiSettingsError;
use crate::user_search_scope::ports::{
    ScopeMembership, ScopeSearch, ScopeSettings, ScopeTeams, ScopeUser, ScopeUsers,
};
use crate::user_search_scope::search::UserQuery;
use crate::user_search_scope::{FilteredUser, SearchParams};

pub enum SettingsMode {
    Value(UiSettingsDict),
    StoredFailure,
    Outage,
}

pub struct FakeSettings {
    pub mode: SettingsMode,
    pub calls: Mutex<usize>,
}

impl FakeSettings {
    pub fn value(settings: UiSettingsDict) -> Self {
        Self {
            mode: SettingsMode::Value(settings),
            calls: Mutex::new(0),
        }
    }

    pub fn flag(flag: bool) -> Self {
        Self::value(settings_with_flag(flag))
    }

    pub fn failure(mode: SettingsMode) -> Self {
        Self {
            mode,
            calls: Mutex::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

pub fn settings_with_flag(flag: bool) -> UiSettingsDict {
    [("scope_user_search_to_org".to_owned(), JsonValue::Bool(flag))]
        .into_iter()
        .collect()
}

#[async_trait]
impl ScopeSettings for FakeSettings {
    async fn ui_settings(&self) -> Result<UiSettingsDict, UiSettingsReadError> {
        *self.calls.lock().unwrap() += 1;
        match &self.mode {
            SettingsMode::Value(settings) => Ok(settings.clone()),
            SettingsMode::StoredFailure => Err(UiSettingsReadError::Stored(
                StoredUiSettingsError::NotAnObject,
            )),
            SettingsMode::Outage => Err(UiSettingsReadError::Table(TableError::Database(
                DbError::Pool {
                    source: PoolFailure {
                        driver: PoolError::Closed,
                    },
                },
            ))),
        }
    }
}

pub enum UserMode {
    Found(ScopeUser),
    NotFound,
    MissingValue,
    Unavailable,
    UnavailableFault(DatabaseFault),
    NoDatabase,
}

pub struct FakeUsers {
    pub mode: UserMode,
    pub calls: Mutex<Vec<String>>,
}

impl FakeUsers {
    pub fn found(user: ScopeUser) -> Self {
        Self {
            mode: UserMode::Found(user),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn failing(mode: UserMode) -> Self {
        Self {
            mode,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ScopeUsers for FakeUsers {
    async fn get_user(&self, user_id: &str) -> Result<Option<ScopeUser>, UserLookupError> {
        self.calls.lock().unwrap().push(user_id.to_owned());
        match &self.mode {
            UserMode::Found(user) => Ok(Some(user.clone())),
            UserMode::NotFound => Err(UserLookupError::NotFound(AuthError::UserNotFound {
                user_id: user_id.to_owned(),
            })),
            UserMode::MissingValue => Err(UserLookupError::UserMissing(UserReadFailure {
                user_id: user_id.to_owned(),
                cause: Box::new(io::Error::other("the read failed")),
            })),
            UserMode::Unavailable => Err(UserLookupError::Unavailable(Box::new(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "connection refused",
            )))),
            UserMode::UnavailableFault(fault) => Err(UserLookupError::Unavailable(Box::new(
                DbLookupError::Database(fault.clone()),
            ))),
            UserMode::NoDatabase => Err(UserLookupError::NoDatabase),
        }
    }
}

pub fn user_in(organizations: &[&str]) -> ScopeUser {
    ScopeUser {
        memberships: organizations
            .iter()
            .map(|organization_id| ScopeMembership {
                organization_id: (*organization_id).to_owned(),
            })
            .collect(),
    }
}

pub fn user_table_with_memberships(user_id: &str, organizations: &[&str]) -> LiteLLMUserTable {
    let memberships = organizations
        .iter()
        .map(|organization_id| {
            serde_json::json!({
                "user_id": user_id,
                "organization_id": organization_id,
                "created_at": "2024-01-01T00:00:00",
                "updated_at": "2024-01-01T00:00:00",
            })
        })
        .collect::<Vec<_>>();
    serde_json::from_value(serde_json::json!({
        "user_id": user_id,
        "organization_memberships": memberships,
    }))
    .unwrap()
}

pub enum TeamMode {
    Teams(Vec<TeamBase<String>>),
    HttpError,
    NoDatabase,
}

pub struct FakeTeams {
    pub mode: TeamMode,
    pub calls: Mutex<Vec<String>>,
}

impl FakeTeams {
    pub fn teams(teams: Vec<TeamBase<String>>) -> Self {
        Self {
            mode: TeamMode::Teams(teams),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn failing(mode: TeamMode) -> Self {
        Self {
            mode,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ScopeTeams for FakeTeams {
    async fn get_team(&self, team_id: &str) -> Result<TeamBase<String>, TeamLookupError> {
        self.calls.lock().unwrap().push(team_id.to_owned());
        match &self.mode {
            TeamMode::Teams(teams) => teams
                .iter()
                .find(|team| team.team_id == team_id)
                .cloned()
                .map_or_else(
                    || {
                        Err(TeamLookupError::TeamNotFound {
                            team_id: team_id.to_owned(),
                        })
                    },
                    Ok,
                ),
            TeamMode::HttpError => Err(TeamLookupError::TeamNotFound {
                team_id: team_id.to_owned(),
            }),
            TeamMode::NoDatabase => Err(TeamLookupError::NoDatabase),
        }
    }
}

pub enum SearchMode {
    Unavailable,
    Other,
}

pub struct FakeSearch {
    pub rows: Vec<FilteredUser>,
    pub error: Option<SearchMode>,
    pub queries: Mutex<Vec<UserQuery>>,
}

impl FakeSearch {
    pub fn rows(rows: Vec<FilteredUser>) -> Self {
        Self {
            rows,
            error: None,
            queries: Mutex::new(Vec::new()),
        }
    }

    pub fn failing(error: SearchMode) -> Self {
        Self {
            rows: Vec::new(),
            error: Some(error),
            queries: Mutex::new(Vec::new()),
        }
    }

    pub fn queries(&self) -> Vec<UserQuery> {
        self.queries.lock().unwrap().clone()
    }
}

#[async_trait]
impl ScopeSearch for FakeSearch {
    async fn find_users(&self, query: &UserQuery) -> Result<Vec<FilteredUser>, DbError> {
        self.queries.lock().unwrap().push(query.clone());
        match &self.error {
            None => Ok(self.rows.clone()),
            Some(SearchMode::Unavailable) => Err(DbError::Pool {
                source: PoolFailure {
                    driver: PoolError::Closed,
                },
            }),
            Some(SearchMode::Other) => Err(DbError::CreateNull),
        }
    }
}

pub fn filtered_user(user_id: &str, user_email: Option<&str>) -> FilteredUser {
    FilteredUser {
        user_id: user_id.to_owned(),
        user_email: user_email.map(str::to_owned),
    }
}

pub fn principal(user: Option<&str>, team: Option<&str>, roles: &[&str]) -> Principal {
    let teams: Vec<serde_json::Value> = team
        .map(|id| vec![serde_json::json!({ "id": id })])
        .unwrap_or_default();
    let user_value = user.map(|id| serde_json::json!({ "id": id }));
    serde_json::from_value(serde_json::json!({
        "principal_type": "human",
        "subject": "helpers",
        "auth_method": "api_key",
        "user": user_value,
        "teams": teams,
        "roles": roles,
    }))
    .unwrap()
}

pub fn default_params() -> SearchParams {
    SearchParams {
        user_id: None,
        user_email: None,
        search: None,
        team_id: None,
        page: DEFAULT_PAGE,
        page_size: UI_DEFAULT_PAGE_SIZE,
    }
}

pub fn params_with_team(team_id: &str) -> SearchParams {
    SearchParams {
        user_id: None,
        user_email: None,
        search: None,
        team_id: Some(team_id.to_owned()),
        page: DEFAULT_PAGE,
        page_size: UI_DEFAULT_PAGE_SIZE,
    }
}

pub fn params_with_user_id(user_id: &str) -> SearchParams {
    SearchParams {
        user_id: Some(user_id.to_owned()),
        user_email: None,
        search: None,
        team_id: None,
        page: DEFAULT_PAGE,
        page_size: UI_DEFAULT_PAGE_SIZE,
    }
}

pub fn params_with_filters(user_id: &str, user_email: &str, search: Option<&str>) -> SearchParams {
    SearchParams {
        user_id: Some(user_id.to_owned()),
        user_email: Some(user_email.to_owned()),
        search: search.map(str::to_owned),
        team_id: None,
        page: DEFAULT_PAGE,
        page_size: UI_DEFAULT_PAGE_SIZE,
    }
}

pub fn params_for(page: i64, page_size: i64) -> SearchParams {
    SearchParams {
        user_id: None,
        user_email: None,
        search: None,
        team_id: None,
        page,
        page_size,
    }
}

pub fn team_row(team_id: &str, organization_id: Option<&str>, admins: &[&str]) -> TeamBase<String> {
    let members: Vec<serde_json::Value> = admins
        .iter()
        .map(|user_id| serde_json::json!({ "user_id": user_id, "role": "admin" }))
        .collect();
    serde_json::from_value(serde_json::json!({
        "team_id": team_id,
        "organization_id": organization_id,
        "members_with_roles": members,
    }))
    .unwrap()
}
