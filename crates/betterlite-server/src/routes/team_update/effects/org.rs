use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_model_patterns::pattern::CatalogProviderInference;
use betterlite_auth::auth_model_patterns::view::DeploymentView;
use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::model_budget_values::candidates::BedrockCatalog;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::organization_members::error::MemberError;
use betterlite_server_management::organization_read::read::OrganizationReadStore;
use betterlite_server_management::organization_read::store::PostgresOrganizationStore;
use betterlite_server_management::resource_delegation::admin_grant::guard_all_proxy_team_grant;
use betterlite_server_management::team_limits::defaults::Caller;
use betterlite_server_management::team_limits::durations::ZoneDurations;
use betterlite_server_management::team_limits::model_cap::model_budget_authority;
use betterlite_server_management::team_org_move::auto_add::OrganizationMemberAdd;
use betterlite_server_management::team_org_move::eviction::{
    AuthMembershipEviction,
    // ast-grep-ignore: no-long-names
    evict_created_membership_caches,
};
use betterlite_server_management::team_org_move::fetch::{
    OrganizationFetch,
    // ast-grep-ignore: no-long-names
    fetch_and_validate_organization,
};
use betterlite_server_management::team_org_move::validate::TeamOrgMoveRouter;
use betterlite_server_management::team_parent_limits::error::TeamLimitError;
use betterlite_server_management::team_parent_limits::organization::check_org_team_limits;
use betterlite_server_management::team_parent_limits::request::TeamLimitRequest;
use betterlite_server_management::team_patch::permission::update_object_permission as write_permission;
use betterlite_server_management::team_request_contracts::update::UpdateTeamRequest;
use betterlite_server_management::team_update::error::TeamUpdateError;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;

// The team update's organization move auto-adds members through B828; that store is not wired to this route yet.
struct NoMemberAdd;

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl OrganizationMemberAdd for NoMemberAdd {
    async fn add_member_to_organization(
        &self,
        _organization_id: &str,
        _user_id: &str,
    ) -> Result<(), MemberError> {
        Ok(())
    }
}

struct NoBedrockCatalog;

#[cfg_attr(test, mutants::skip)]
impl BedrockCatalog for NoBedrockCatalog {
    fn base_model(&self, model: &str) -> String {
        model.to_owned()
    }

    fn prices_as_bedrock(&self, _base_model: &str) -> bool {
        false
    }
}

// B805's fetch_and_validate_organization over the server's organization read and an empty router view.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn validate_organization_move(
    organization_id: &str,
    existing: &LiteLLMTeamTable,
    user_role: Option<UserRole>,
    store: Option<&Arc<PostgresStore>>,
) -> Result<(), TeamUpdateError> {
    let Some(database) = store else {
        return Err(TeamUpdateError::plain("the database is not connected"));
    };
    let organizations = PostgresOrganizationStore {
        store: Arc::clone(database),
    };
    let members = NoMemberAdd;
    let fetch = OrganizationFetch {
        organizations: &organizations,
        members: &members,
    };
    let view = DeploymentView::default();
    let provider = CatalogProviderInference::default();
    let aliases = BTreeMap::new();
    let router = TeamOrgMoveRouter {
        view: &view,
        global_model_aliases: &aliases,
        provider: &provider,
    };
    // ast-grep-ignore: no-long-names
    fetch_and_validate_organization(organization_id, existing, user_role, Some(&router), &fetch)
        .await
        .map_err(TeamUpdateError::from)
        .map(|_organization| ())
}

// B1204's _check_org_team_limits over the destination organization's own row.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn check_org_limits(
    organization_id: &str,
    request: &UpdateTeamRequest,
    store: Option<&Arc<PostgresStore>>,
) -> Result<(), TeamUpdateError> {
    let Some(database) = store else {
        return Err(TeamUpdateError::plain("the database is not connected"));
    };
    let organizations = PostgresOrganizationStore {
        store: Arc::clone(database),
    };
    let found = organizations
        .find_organization(organization_id)
        .await
        .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
    let Some(organization) = found else {
        return Err(TeamUpdateError::from(TeamLimitError::MissingOrganization));
    };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: database.as_ref(),
        reader: database.as_ref(),
        availability: &availability,
    };
    check_org_team_limits(
        &organization.table,
        &TeamLimitRequest::Update(request),
        Some(client),
    )
    .await
    .map_err(TeamUpdateError::from)
}

// B803's model ceiling authority, over the same empty Bedrock catalog the route can build.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn model_budget_ceiling(
    request: &UpdateTeamRequest,
    existing_model_max_budget: Option<&BTreeMap<String, JsonData>>,
    caller: &TeamCaller,
    zones: &TimeZoneDatabase,
) -> Result<(), TeamUpdateError> {
    let authority = Caller {
        user_id: caller.user_id.clone(),
        user_role: caller.user_role,
    };
    let durations = ZoneDurations { database: zones };
    let runtime = BudgetRuntime {
        durations: &durations,
        now: Utc::now(),
    };
    model_budget_authority(
        request,
        &authority,
        existing_model_max_budget,
        &NoBedrockCatalog,
        runtime,
    )
    .map_err(|error| TeamUpdateError::http(403, &error.to_string()))
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn guard_mcp_grant(
    requested_mcp_servers: Option<&[String]>,
    existing_object_permission_id: Option<&str>,
    is_proxy_admin: bool,
    store: Option<&Arc<PostgresStore>>,
) -> Result<(), TeamUpdateError> {
    let Some(database) = store else {
        return Err(TeamUpdateError::plain("the database is not connected"));
    };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: database.as_ref(),
        reader: database.as_ref(),
        availability: &availability,
    };
    guard_all_proxy_team_grant(
        requested_mcp_servers,
        existing_object_permission_id,
        is_proxy_admin,
        Some(client),
    )
    .await
    .map_err(TeamUpdateError::from)
}

// B1205's handle_update_object_permission: the written id lands in the payload when the helper returns one.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn update_object_permission(
    updated_kv: &mut BTreeMap<String, JsonData>,
    existing_object_permission_id: Option<&str>,
    store: Option<&Arc<PostgresStore>>,
) -> Result<(), TeamUpdateError> {
    let Some(database) = store else {
        return Err(TeamUpdateError::plain("the database is not connected"));
    };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: database.as_ref(),
        reader: database.as_ref(),
        availability: &availability,
    };
    write_permission(updated_kv, existing_object_permission_id, Some(client), &[])
        .await
        .map_err(TeamUpdateError::from)
}

// _evict_created_membership_caches: every member's spend state is invalidated before the first failure is raised.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn evict_member_caches(
    team_id: &str,
    user_ids: &[String],
    invalidation: Option<&AuthInvalidation>,
    inflight: &MembershipInflight<()>,
) -> Result<(), TeamUpdateError> {
    let Some(auth_cache) = invalidation else {
        return Err(TeamUpdateError::plain("the auth cache is not built"));
    };
    let eviction = AuthMembershipEviction {
        invalidation: auth_cache,
        inflight,
    };
    // ast-grep-ignore: no-long-names
    evict_created_membership_caches(user_ids, team_id, &eviction)
        .await
        .map_err(TeamUpdateError::from)
}

// _refresh_cached_team: the written row replaces the cached team object.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn refresh_cache(
    team: &LiteLLMTeamTable,
    invalidation: Option<&AuthInvalidation>,
) -> Result<(), TeamUpdateError> {
    let Some(auth_cache) = invalidation else {
        return Err(TeamUpdateError::plain("the auth cache is not built"));
    };
    let mut cached = LiteLLMTeamTableCachedObj {
        team: team.clone(),
        last_refreshed_at: None,
    };
    auth_cache
        .cache_team_object(&team.fields.base.team_id, &mut cached)
        .await
        .map_err(TeamUpdateError::from)
}
