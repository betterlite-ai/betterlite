use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::management_admins::adapters::PostgresTeamReads;
use betterlite_server_management::key_list::error::ScopeFailure;
use betterlite_server_management::key_list::scope::{
    AliasScope, AliasScopeSql, KeyListScope, ScopeSelectors,
};

use crate::key_list_filters::error::KeyListFiltersError;
use crate::key_list_filters::postgres::PostgresKeyListFiltersStore;
use crate::key_list_filters::selectors::KeyListSelectors;
use crate::key_list_filters::validate::validate_key_list_check;
use crate::key_list_filters::{alias_scope, teams};
use crate::team_access::caller::TeamCaller;

// B781's caller scope behind the port the management orchestration calls
pub(super) struct ProductionListScope<'scope> {
    pub auth: &'scope UserAPIKeyAuth,
    pub team_caller: &'scope TeamCaller,
    pub filters: Option<&'scope PostgresKeyListFiltersStore>,
    pub team_reads: Option<&'scope PostgresTeamReads>,
    pub teams: Option<&'scope TeamLookup>,
}

// these adapters are reached only through the routes the oracle cases drive over HTTP, which nextest never mounts
#[async_trait]
impl KeyListScope for ProductionListScope<'_> {
    type User = LiteLLMUserTable;
    type Team = LiteLLMTeamTable;

    #[cfg_attr(test, mutants::skip)]
    async fn validate(
        &self,
        selectors: &ScopeSelectors<'_>,
    ) -> Result<Option<LiteLLMUserTable>, ScopeFailure> {
        let (Some(filters), Some(teams)) = (self.filters, self.teams) else {
            return Err(ScopeFailure::Read(String::from("Database not connected")));
        };
        let selection = KeyListSelectors {
            user_id: selectors.user_id,
            team_id: selectors.team_id,
            organization_id: selectors.organization_id,
            key_alias: selectors.key_alias,
            key_hash: selectors.key_hash,
        };
        validate_key_list_check(self.auth, &selection, filters, teams)
            .await
            .map_err(|error| scope_failure(&error))
    }

    #[cfg_attr(test, mutants::skip)]
    async fn team_objects(
        &self,
        user: Option<&LiteLLMUserTable>,
    ) -> Result<Vec<LiteLLMTeamTable>, ScopeFailure> {
        let Some(read) = self.team_reads else {
            return Err(ScopeFailure::Read(String::from("Database not connected")));
        };
        teams::fetch_user_team_objects(user, read)
            .await
            .map_err(|error| scope_failure(&error))
    }

    #[cfg_attr(test, mutants::skip)]
    fn member_team_ids(&self, teams: &[LiteLLMTeamTable]) -> Vec<String> {
        teams::member_team_ids(self.team_caller, teams)
    }

    #[cfg_attr(test, mutants::skip)]
    fn admin_team_ids(&self, teams: &[LiteLLMTeamTable]) -> Vec<String> {
        teams::admin_team_ids(self.team_caller, teams)
    }

    #[cfg_attr(test, mutants::skip)]
    fn list_permission_team_ids(&self, teams: &[LiteLLMTeamTable]) -> Vec<String> {
        teams::list_permission_team_ids(self.team_caller, teams)
    }
}

// B781's non-admin alias scope, bound after the fixed predicates the endpoint already placed
pub(super) struct ProductionAliasScope<'scope> {
    pub caller: &'scope TeamCaller,
    pub filters: Option<&'scope PostgresKeyListFiltersStore>,
}

#[async_trait]
impl AliasScope for ProductionAliasScope<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn alias_scope(&self, bound_before: &[String]) -> Result<AliasScopeSql, ScopeFailure> {
        let Some(filters) = self.filters else {
            return Err(ScopeFailure::Read(String::from("Database not connected")));
        };
        let mut params: Vec<JsonData> =
            bound_before.iter().cloned().map(JsonData::String).collect();
        let before = params.len();
        let mut where_parts: Vec<String> = Vec::new();
        alias_scope::apply_non_admin_alias_scope(
            self.caller,
            filters,
            &mut params,
            &mut where_parts,
        )
        .await
        .map_err(|error| scope_failure(&error))?;
        let mut appended = Vec::new();
        for value in params.into_iter().skip(before) {
            let JsonData::String(text) = value else {
                return Err(ScopeFailure::Read(String::from(
                    "the alias scope bound a non-string parameter",
                )));
            };
            appended.push(text);
        }
        Ok(AliasScopeSql {
            params: appended,
            where_parts,
        })
    }
}

// a ProxyException denial keeps its own type and param, the two HTTPException-like failures take the route's mapping
#[cfg_attr(test, mutants::skip)]
fn scope_failure(error: &KeyListFiltersError) -> ScopeFailure {
    if let Some(exception) = error.proxy_exception() {
        return ScopeFailure::Proxy(Box::new(exception));
    }
    // B781 reports every non-ProxyException denial at 403 and every repository failure at none
    if error.status() == Some(403_u16) {
        ScopeFailure::Forbidden(error.to_string())
    } else {
        ScopeFailure::Read(error.to_string())
    }
}
