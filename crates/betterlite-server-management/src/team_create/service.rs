use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::team_create::Settings as LegacyDefaults;
use betterlite_config::sections::team_fields::Settings as TeamFieldsSettings;
use betterlite_config::sections::team_limits::Settings as TeamLimitSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::team_callbacks::cipher::CallbackVarsCipher;
use crate::team_fields::validation::TeamMetadataValidatorRegistry;
use crate::team_limits::defaults::Caller;
use crate::team_member_budgets::ports::{BudgetIdGenerator, MemberBudgetWrites};
use crate::team_parent_limits::request::TeamLimitRequest;
use crate::team_parent_limits::user::check_user_team_limits;
use crate::team_request_contracts::create::NewTeamRequest;

use super::error::TeamCreateError;
use super::fields::{FieldReset, Snapshot};
use super::ports::{InsertedTeam, TeamCreateAudit, TeamCreateBackend};
use super::service_checks::CallerFacts;
use super::{defaults, fields, preflight, service_checks};

pub struct TeamCreateCall<'call> {
    pub request: &'call NewTeamRequest,
    pub caller: &'call UserAPIKeyAuth,
    pub principal: &'call Principal,
    pub litellm_changed_by: Option<&'call str>,
}

pub struct TeamCreatePorts<'ports> {
    pub backend: &'ports dyn TeamCreateBackend,
    pub budget_writes: &'ports dyn MemberBudgetWrites,
    pub budget_ids: &'ports dyn BudgetIdGenerator,
    pub users: &'ports UserLookup,
    pub cipher: &'ports dyn CallbackVarsCipher,
    pub audit: &'ports dyn TeamCreateAudit,
}

pub struct TeamCreateSettings<'settings> {
    pub team_limits: &'settings TeamLimitSettings,
    pub legacy_defaults: &'settings LegacyDefaults,
    pub budget_reset: &'settings BudgetResetSettings,
    pub clocks: ResetClocks<'settings>,
    pub timezone_database: &'settings TimeZoneDatabase,
    pub models: Option<&'settings ModelRepository<'settings>>,
    pub configured: Option<&'settings DeploymentCatalog>,
    pub metadata_validators: &'settings TeamMetadataValidatorRegistry,
    pub metadata_settings: &'settings TeamFieldsSettings,
    pub proxy_admin_name: &'settings str,
    pub now: DateTime<Utc>,
}

// new_team in the source's order: preflight, the id, defaults, ceilings, creator, guards, rows, members, audit.
pub async fn create_team(
    ports: &TeamCreatePorts<'_>,
    settings: &TeamCreateSettings<'_>,
    call: TeamCreateCall<'_>,
) -> Result<LiteLLMTeamTable, TeamCreateError> {
    if !ports.backend.has_database() {
        return Err(TeamCreateError::NoDatabase);
    }
    let mut data = call.request.clone();
    let (team_id, facts) = prepare(ports, settings, &call, &mut data).await?;
    let (snapshot, inserted) = write_rows(ports, settings, &data, &team_id, &facts).await?;
    let team = add_members(ports, settings, &call, &data, inserted).await?;
    service_checks::schedule_audit(
        ports.audit,
        &snapshot,
        &team,
        &team_id,
        call.litellm_changed_by,
        call.caller,
        settings.proxy_admin_name,
    )?;
    Ok(team)
}

// every check that runs before the first row: amounts, guards, soft budget, the admin-only fields,
// the id, the defaults, the organization ceiling, the user ceiling, the creator and the validators
async fn prepare(
    ports: &TeamCreatePorts<'_>,
    settings: &TeamCreateSettings<'_>,
    call: &TeamCreateCall<'_>,
    data: &mut NewTeamRequest,
) -> Result<(String, CallerFacts), TeamCreateError> {
    preflight::check_budget_amounts(data)?;
    preflight::check_budget_guards(
        data,
        settings.budget_reset,
        settings.clocks,
        settings.timezone_database,
    )?;
    preflight::check_soft_budget(data)?;
    preflight::check_admin_only(data, call.caller)?;
    // the source's license team-count cap is a paid-tier gate betterlite does not carry (docs/deviations/B804.yaml)
    let team_id = service_checks::team_id(data, ports.backend).await?;
    data.team.team_id = Some(team_id.clone());
    defaults::apply_defaults(data, settings.team_limits, settings.legacy_defaults)?;
    service_checks::check_organization(data, ports.backend).await?;
    let facts = service_checks::caller_facts(call.caller)?;
    if facts.user_role != Some(UserRole::ProxyAdmin) && data.team.organization_id.is_none() {
        check_user_team_limits(&TeamLimitRequest::New(data), call.caller, ports.users)
            .await
            .map_err(TeamCreateError::from)?;
    }
    defaults::add_creator(
        data,
        &Caller {
            user_id: facts.user_id.clone(),
            user_role: facts.user_role,
        },
        settings.team_limits,
    );
    service_checks::check_caller_guards(data, call.principal)?;
    service_checks::strip_system_metadata(data);
    service_checks::check_validators(data, &team_id, &facts, settings).await?;
    Ok((team_id, facts))
}

// the partial writes: the alias row, the field image, the permission row, the member budget and the team insert
async fn write_rows(
    ports: &TeamCreatePorts<'_>,
    settings: &TeamCreateSettings<'_>,
    data: &NewTeamRequest,
    team_id: &str,
    facts: &CallerFacts,
) -> Result<(Snapshot, InsertedTeam), TeamCreateError> {
    let model_id = service_checks::create_alias(ports.backend, data, facts, settings).await?;
    let mut fields = fields::project(data, team_id, model_id)?;
    let is_proxy_admin = facts.user_role == Some(UserRole::ProxyAdmin);
    ports
        .backend
        .set_object_permission(&mut fields, is_proxy_admin)
        .await?;
    service_checks::create_member_budget(data, ports, &mut fields).await?;
    let snapshot = fields::finish(
        &mut fields,
        data,
        &FieldReset {
            settings: settings.budget_reset,
            now: settings.now,
            database: settings.timezone_database,
        },
        ports.cipher,
    )?;
    let inserted = ports.backend.insert_team(fields).await?;
    ports
        .backend
        .invalidate_access_groups(&inserted.affected_access_groups)
        .await?;
    Ok((snapshot, inserted))
}

// after the commit: the members and their user rows, under the team lock, then the roster the answer carries
async fn add_members(
    ports: &TeamCreatePorts<'_>,
    settings: &TeamCreateSettings<'_>,
    call: &TeamCreateCall<'_>,
    data: &NewTeamRequest,
    inserted: InsertedTeam,
) -> Result<LiteLLMTeamTable, TeamCreateError> {
    let mut team = inserted.team;
    let roster = data.team.members_with_roles.clone();
    ports
        .backend
        .add_members(&mut team, &roster, call.caller, settings.proxy_admin_name)
        .await?;
    Ok(team)
}
