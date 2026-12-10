use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, get_org_object};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::management_routes::key_routes::KeyManagementRoute;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_server_base::key_fields::base::KeyRequestBase;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::key_team::can_execute_key_route;
use betterlite_server_base::team_access::permissions::enforce_group_assignment;
use betterlite_server_management::key_access::common::common_key_access_checks;
use betterlite_server_management::key_block::access::{AccessDependencies, check_key_admin_access};
use betterlite_server_management::key_block::error::KeyBlockError;
use betterlite_server_management::key_block::ports::KeyBlockTeams;
use betterlite_server_management::key_block::postgres::PostgresKeyBlock;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_limit_policy::checks::{
    check_org_key_limits, check_project_key_limits, check_team_key_limits, validate_org_assignment,
};
use betterlite_server_management::key_limit_policy::reads::PostgresKeyLimitReads;
use betterlite_server_management::key_limit_policy::request::KeyLimitRequest;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_patch_policy::deps::PatchPolicyChecks;
// ast-grep-ignore: no-long-names - B1219 owns this pinned LiteLLM function name.
use betterlite_server_management::key_reassignment::end_user_budget::validate_end_user_budget_id_change as validate_budget_change;
use betterlite_server_management::key_reassignment::team_change::{
    TeamChangeDeps, validate_key_team_change,
};
use betterlite_server_management::key_regenerate::error::{team_access_failure, team_failure};
use betterlite_server_management::key_update::error::resolve_failure;

use super::support::{NO_DATABASE, block_failure, failure, limit_failure, org_failure};

// The reads _validate_update_key_data makes after the key row is known: teams, orgs, limits and model access.
pub(super) struct Checks<'deps> {
    pub(super) store: Option<&'deps PostgresStore>,
    pub(super) teams: &'deps TeamLookup,
    pub(super) access: &'deps TeamAccess,
    pub(super) reads: Option<&'deps PostgresKeyLimitReads>,
    pub(super) prisma: Option<PrismaClient<'deps>>,
    pub(super) registry: &'deps SharedRegistry,
    pub(super) mcp_rows: Option<&'deps McpTableStore<'deps>>,
    pub(super) aliases: BTreeMap<String, String>,
    pub(super) max_recurse_depth: i64,
}

// get_team_object(check_db_only=True) for the target key's team, as the block and member checks read it
struct Teams<'deps> {
    lookup: &'deps TeamLookup,
}

#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl KeyBlockTeams for Teams<'_> {
    async fn load(&self, team_id: &str) -> Result<TeamBase<String>, KeyBlockError> {
        let team = get_team_object(
            self.lookup,
            TeamRequest {
                team_id,
                source: TeamSource::Writer,
                team_id_upsert: false,
            },
        )
        .await
        .map_err(|error| KeyBlockError::TeamLookup(Box::new(error)))?;
        Ok(team.team.fields.base)
    }
}

#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl PatchPolicyChecks for Checks<'_> {
    async fn fresh_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure> {
        fresh_team_row(self.teams, team_id).await
    }

    async fn fresh_org(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, CaughtFailure> {
        fresh_org_row(self.reads, organization_id).await
    }

    async fn common_access(
        &self,
        caller: &TeamCaller,
        data: &KeyRequestBase,
        user_id: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        common_key_access_checks(caller, data, user_id).map_err(CaughtFailure::from)
    }

    async fn team_route(
        &self,
        caller: &TeamCaller,
        key_team_id: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        can_execute_key_route(
            caller,
            KeyManagementRoute::KeyUpdate,
            key_team_id,
            self.teams,
        )
        .await
        .map_err(|error| team_access_failure(&error))
    }

    async fn key_admin_access(
        &self,
        caller: &CreateCaller,
        team_caller: &TeamCaller,
        hashed_token: Option<&str>,
        route: &str,
    ) -> Result<(), CaughtFailure> {
        let Some(store) = self.store else {
            return Err(failure(String::from(NO_DATABASE)));
        };
        let block = PostgresKeyBlock { store };
        let teams = Teams { lookup: self.teams };
        let deps = AccessDependencies {
            store: &block,
            teams: &teams,
            org_roles: Arc::clone(&self.access.org_roles),
        };
        check_key_admin_access(
            caller,
            team_caller,
            hashed_token.unwrap_or_default(),
            route,
            &deps,
        )
        .await
        .map_err(|error| block_failure(&error))
    }

    async fn team_key_limits(
        &self,
        team: &LiteLLMTeamTableCachedObj,
        request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        checked_limits(self.reads, LimitScope::Team(team), request).await
    }

    async fn project_key_limits(
        &self,
        project_id: &str,
        request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        checked_limits(self.reads, LimitScope::Project(project_id), request).await
    }

    async fn org_key_limits(
        &self,
        organization: &OrganizationTable,
        request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        checked_limits(self.reads, LimitScope::Organization(organization), request).await
    }

    async fn org_assignment(
        &self,
        caller_user_id: Option<&str>,
        organization_id: &str,
    ) -> Result<(), CaughtFailure> {
        let Some(reads) = self.reads else {
            return Err(failure(String::from(NO_DATABASE)));
        };
        validate_org_assignment(caller_user_id, organization_id, reads)
            .await
            .map_err(limit_failure)
    }

    async fn end_user_budget(
        &self,
        requested: Option<&str>,
        existing: Option<&str>,
        caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        validate_budget_change(requested, existing, caller, self.prisma)
            .await
            .map_err(|error| resolve_failure(&error))
    }

    async fn team_change(
        &self,
        key: &LiteLLMVerificationToken,
        team: &LiteLLMTeamTable,
        caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        let provider = UnresolvedProviderInference;
        let context = ModelAccessContext {
            view: None,
            global_model_aliases: &self.aliases,
            compaction: None,
            provider: &provider,
            max_recurse_depth: self.max_recurse_depth,
        };
        let deps = TeamChangeDeps {
            access: self.access,
            teams: Some(self.teams),
            context: &context,
        };
        validate_key_team_change(key, team, caller, &deps)
            .await
            .map_err(|error| resolve_failure(&error))
    }

    fn access_groups(
        &self,
        caller: &TeamCaller,
        team: Option<&LiteLLMTeamTableCachedObj>,
        access_group_ids: Option<&[String]>,
    ) -> Result<(), CaughtFailure> {
        enforce_group_assignment(
            caller,
            team.map(|found| &found.team.fields.base),
            access_group_ids,
        )
        .map_err(|error| team_access_failure(&error))
    }
}

enum LimitScope<'key> {
    Team(&'key LiteLLMTeamTableCachedObj),
    Project(&'key str),
    Organization(&'key OrganizationTable),
}
// _enforce_upperbound_key_params for the team, project or org the update resolved
#[cfg_attr(test, mutants::skip)]
async fn checked_limits(
    reads: Option<&PostgresKeyLimitReads>,
    scope: LimitScope<'_>,
    request: &KeyLimitRequest,
) -> Result<(), CaughtFailure> {
    let Some(limits) = reads else {
        return Err(failure(String::from(NO_DATABASE)));
    };
    let checked = match scope {
        LimitScope::Team(team) => check_team_key_limits(team, request, limits).await,
        LimitScope::Project(project) => check_project_key_limits(project, request, limits).await,
        LimitScope::Organization(org) => check_org_key_limits(org, request, limits).await,
    };
    checked.map_err(limit_failure)
}

// get_team_object(check_db_only=True): a team the key is not in yet is absent, not an error
#[cfg_attr(test, mutants::skip)]
async fn fresh_team_row(
    lookup: &TeamLookup,
    team_id: &str,
) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure> {
    let request = TeamRequest {
        team_id,
        source: TeamSource::Writer,
        team_id_upsert: false,
    };
    match get_team_object(lookup, request).await {
        Ok(team) => Ok(Some(team)),
        Err(TeamLookupError::TeamNotFound { .. } | TeamLookupError::NotInCache { .. }) => Ok(None),
        Err(error) => Err(team_failure(&error)),
    }
}

// get_org_object: an org the key is not in yet is absent, not an error
#[cfg_attr(test, mutants::skip)]
async fn fresh_org_row(
    reads: Option<&PostgresKeyLimitReads>,
    organization_id: &str,
) -> Result<Option<OrganizationTable>, CaughtFailure> {
    let limits = reads.ok_or_else(|| failure(String::from(NO_DATABASE)))?;
    let found = get_org_object(
        &limits.projects,
        OrgId::Text(organization_id.to_owned()),
        true,
    )
    .await;
    match found {
        Err(OrgLookupError::NotFound { .. }) => Ok(None),
        other => other.map_err(org_failure),
    }
}
