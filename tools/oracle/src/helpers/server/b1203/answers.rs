use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_rows::team::TeamBase;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_base::key_fields::values::InsensitiveContains;
use betterlite_server_management::ui_settings_state::cache::UiSettingsReadError;
use betterlite_server_management::user_contracts::search::UserSearchTerm;
use betterlite_server_management::user_search_scope::answer::{SearchResponse, answer};
use betterlite_server_management::user_search_scope::ports::{
    ScopeMembership, ScopeSearch, ScopeSettings, ScopeTeams, ScopeUser, ScopeUsers,
};
use betterlite_server_management::user_search_scope::search::UserQuery;
use betterlite_server_management::user_search_scope::{
    FilteredUser, SearchDeps, SearchParams, ui_search,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

use super::input::{Caller, Input, Role, RowCase, Step};

pub(crate) fn run(input: &Input) -> HelperResult {
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let mut results = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        results.push(run_step(step, &runtime)?);
    }
    Ok(serde_json::to_value(results)?)
}

// ui_view_users' answer plus the find_many call the route made, as the two runtimes see it.
#[derive(Debug, Serialize)]
struct StepResult {
    status: u16,
    body: Value,
    query: Option<QueryOut>,
}

#[derive(Debug, Serialize)]
struct QueryOut {
    #[serde(rename = "where")]
    clauses: WhereOut,
    skip: i64,
    take: i64,
    order: OrderOut,
}

// The Prisma where dict: the individual filters AND the search OR, minus None.
#[derive(Debug, Default, Serialize)]
struct WhereOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<InsensitiveContains>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_email: Option<InsensitiveContains>,
    #[serde(skip_serializing_if = "Option::is_none")]
    organization_memberships: Option<MembershipsOut>,
    #[serde(rename = "OR", skip_serializing_if = "Option::is_none")]
    or: Option<Vec<UserSearchTerm>>,
}

#[derive(Debug, Serialize)]
struct MembershipsOut {
    some: OrganizationSome,
}

#[derive(Debug, Serialize)]
struct OrganizationSome {
    organization_id: OrganizationIn,
}

#[derive(Debug, Serialize)]
struct OrganizationIn {
    #[serde(rename = "in")]
    ids: Vec<String>,
}

#[derive(Debug, Serialize)]
struct OrderOut {
    created_at: &'static str,
}

impl QueryOut {
    fn from_query(query: UserQuery) -> Self {
        let order = if query
            .rendered_sql()
            .sql
            .contains("ORDER BY \"created_at\" DESC")
        {
            OrderOut { created_at: "desc" }
        } else {
            OrderOut { created_at: "asc" }
        };
        let organization_memberships = query.organization_ids.as_ref().map(|ids| MembershipsOut {
            some: OrganizationSome {
                organization_id: OrganizationIn { ids: ids.clone() },
            },
        });
        Self {
            clauses: WhereOut {
                user_id: query.user_id,
                user_email: query.user_email,
                organization_memberships,
                or: query.search.map(|search| search.or),
            },
            skip: query.skip,
            take: query.take,
            order,
        }
    }
}

fn case_search_params(step: &Step) -> SearchParams {
    SearchParams {
        user_id: step.params.user_id.clone(),
        user_email: step.params.user_email.clone(),
        search: step.params.search.clone(),
        team_id: step.params.team_id.clone(),
        page: step.params.page,
        page_size: step.params.page_size,
    }
}

fn run_step(step: &Step, runtime: &Runtime) -> Result<StepResult, Box<HelperError>> {
    let principal: Principal = serde_json::from_value(principal_value(&step.caller))?;
    let params = case_search_params(step);
    let settings = CaseSettings {
        settings: step.settings.clone(),
    };
    let users = CaseUsers {
        user_missing: step.user_missing.0,
        memberships: step
            .memberships
            .iter()
            .map(|membership| ScopeMembership {
                organization_id: membership.organization_id.clone(),
            })
            .collect(),
    };
    let teams = CaseTeams {
        teams: step.teams.clone(),
    };
    let search = CaseSearch::new(&step.rows);
    let deps = SearchDeps {
        database_connected: true,
        settings: &settings,
        users: &users,
        teams: &teams,
        search: &search,
    };
    let response: SearchResponse = answer(runtime.block_on(ui_search(&deps, &principal, &params)));
    Ok(StepResult {
        status: response.status,
        body: serde_json::to_value(response.body)?,
        query: search.recorded().map(QueryOut::from_query),
    })
}

fn principal_value(caller: &Caller) -> Value {
    let teams = match caller.team_id.as_ref() {
        Some(team_id) => json!([{ "id": team_id }]),
        None => json!([]),
    };
    let roles = match caller.role {
        Some(Role::ProxyAdmin) => json!(["platform_admin"]),
        Some(Role::ProxyAdminViewer) => json!(["platform_viewer"]),
        None => json!([]),
    };
    json!({
        "principal_type": "human",
        "subject": "b1203",
        "auth_method": "api_key",
        "user": caller.user_id.as_ref().map(|user_id| json!({ "id": user_id })),
        "teams": teams,
        "roles": roles,
    })
}

struct CaseSettings {
    settings: UiSettingsDict,
}

#[async_trait]
impl ScopeSettings for CaseSettings {
    async fn ui_settings(&self) -> Result<UiSettingsDict, UiSettingsReadError> {
        Ok(self.settings.clone())
    }
}

struct CaseUsers {
    user_missing: bool,
    memberships: Vec<ScopeMembership>,
}

#[async_trait]
impl ScopeUsers for CaseUsers {
    async fn get_user(&self, _user_id: &str) -> Result<Option<ScopeUser>, UserLookupError> {
        if self.user_missing {
            return Ok(None);
        }
        Ok(Some(ScopeUser {
            memberships: self.memberships.clone(),
        }))
    }
}

struct CaseTeams {
    teams: Vec<TeamBase<String>>,
}

#[async_trait]
impl ScopeTeams for CaseTeams {
    async fn get_team(&self, team_id: &str) -> Result<TeamBase<String>, TeamLookupError> {
        self.teams
            .iter()
            .find(|team| team.team_id == team_id)
            .cloned()
            .ok_or_else(|| TeamLookupError::TeamNotFound {
                team_id: team_id.to_owned(),
            })
    }
}

struct CaseSearch {
    rows: Vec<FilteredUser>,
    query: Mutex<Option<UserQuery>>,
}

impl CaseSearch {
    fn new(rows: &[RowCase]) -> Self {
        Self {
            rows: rows
                .iter()
                .map(|row| FilteredUser {
                    user_id: row.user_id.clone(),
                    user_email: row.user_email.clone(),
                })
                .collect(),
            query: Mutex::new(None),
        }
    }

    fn recorded(&self) -> Option<UserQuery> {
        let guard = self.query.lock().unwrap_or_else(PoisonError::into_inner);
        guard.clone()
    }
}

#[async_trait]
impl ScopeSearch for CaseSearch {
    async fn find_users(&self, query: &UserQuery) -> Result<Vec<FilteredUser>, DbError> {
        let mut slot = self.query.lock().unwrap_or_else(PoisonError::into_inner);
        *slot = Some(query.clone());
        Ok(self.rows.clone())
    }
}
