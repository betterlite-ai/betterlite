use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_models::decisions::Json;
use uuid::Uuid;

use crate::router_weight_references::settings::validate_settings_weights;
use crate::team_fields::metadata::{MetadataRequest, TeamMetadataOperation, TeamMetadataRequester};
// ast-grep-ignore: no-long-names - LiteLLM names this validator
use crate::team_fields::validation::validate_team_metadata_if_configured;
use crate::team_logging_controls::caller::LoggingCaller;
// ast-grep-ignore: no-long-names - LiteLLM names this method
use crate::team_member_budgets::create::create_team_member_budget_table;
use crate::team_member_budgets::input::{MemberBudgetLimits, NewTeamMemberBudget};
// ast-grep-ignore: no-long-names - LiteLLM names this method
use crate::team_member_budgets::pure::{should_create_budget, strip_system_managed_metadata_keys};
use crate::team_parent_limits::request::TeamLimitRequest;
use crate::team_request_contracts::create::NewTeamRequest;
use betterlite_server_base::management_guards::caller::{
    check_guardrail_opt_out, check_passthrough_routes,
};

use super::error::TeamCreateError;
use super::fields::Snapshot;
use super::ports::{TeamCreateAudit, TeamCreateAuditEntry, TeamCreateBackend};
use super::service::{TeamCreateCall, TeamCreatePorts, TeamCreateSettings};

#[derive(Debug, serde::Deserialize)]
pub(super) struct CallerFacts {
    #[serde(default, rename = "user_id")]
    pub(super) id: Option<String>,
    #[serde(default, rename = "user_email")]
    pub(super) email: Option<String>,
    #[serde(default, rename = "user_role")]
    pub(super) role: Option<UserRole>,
}

pub(super) async fn team_id(
    data: &NewTeamRequest,
    backend: &dyn TeamCreateBackend,
) -> Result<String, TeamCreateError> {
    let Some(supplied) = data.team.team_id.clone() else {
        return Ok(Uuid::new_v4().to_string());
    };
    if supplied == UI_TEAM_ID {
        return Err(TeamCreateError::Http {
            status: 400,
            message: format!(
                "team_id '{UI_TEAM_ID}' is reserved for LiteLLM UI dashboard sessions and cannot be used for a real team. Please use a different team id."
            ),
        });
    }
    if backend.team_exists(&supplied).await? {
        return Err(TeamCreateError::Http {
            status: 400,
            message: format!(
                "Team id = {supplied} already exists. Please use a different team id."
            ),
        });
    }
    Ok(supplied)
}

pub(super) async fn check_organization(
    data: &NewTeamRequest,
    backend: &dyn TeamCreateBackend,
) -> Result<(), TeamCreateError> {
    let Some(organization_id) = data.team.organization_id.clone() else {
        return Ok(());
    };
    let Some(organization) = backend.organization(&organization_id).await? else {
        return Err(TeamCreateError::Http {
            status: 400,
            message: format!("Organization not found for organization_id={organization_id}"),
        });
    };
    backend
        .check_org_limits(&organization, &TeamLimitRequest::New(data))
        .await
}

pub(super) fn check_caller_guards(
    data: &NewTeamRequest,
    principal: &Principal,
) -> Result<(), TeamCreateError> {
    let metadata = data.team.metadata.clone().map(JsonData::Object);
    check_passthrough_routes(
        principal,
        data.extra.allowed_passthrough_routes.as_deref(),
        metadata.as_ref(),
        "team",
    )?;
    check_guardrail_opt_out(
        principal,
        data.extra.disable_global_guardrails,
        metadata.as_ref(),
        None,
        "team",
    )?;
    Ok(())
}

pub(super) fn strip_system_metadata(data: &mut NewTeamRequest) {
    let Some(metadata) = data.team.metadata.as_mut() else {
        return;
    };
    let mut value = JsonData::Object(metadata.clone());
    // ast-grep-ignore: no-long-names - LiteLLM names this method
    strip_system_managed_metadata_keys(&mut value);
    if let JsonData::Object(cleaned) = value {
        *metadata = cleaned;
    }
}

pub(super) async fn check_validators(
    data: &NewTeamRequest,
    team_id: &str,
    facts: &CallerFacts,
    settings: &TeamCreateSettings<'_>,
) -> Result<(), TeamCreateError> {
    check_metadata_validator(data, team_id, facts, settings).await?;
    check_router_weights(data, team_id, settings).await
}

async fn check_metadata_validator(
    data: &NewTeamRequest,
    team_id: &str,
    facts: &CallerFacts,
    settings: &TeamCreateSettings<'_>,
) -> Result<(), TeamCreateError> {
    let metadata = data
        .team
        .metadata
        .as_ref()
        .map_or(JsonData::Null, |entries| JsonData::Object(entries.clone()));
    // ast-grep-ignore: no-long-names - LiteLLM names this validator
    validate_team_metadata_if_configured(
        MetadataRequest {
            operation: TeamMetadataOperation::Create,
            metadata: &metadata,
            existing_metadata: None,
            team_id: Some(team_id),
            team_alias: data.team.team_alias.as_deref(),
            requester: TeamMetadataRequester {
                user_id: facts.id.clone(),
                user_email: facts.email.clone(),
                user_role: facts.role.map(|role| role.to_string()),
            },
        },
        settings.metadata_validators,
        settings.metadata_settings,
    )
    .await
    .map_err(TeamCreateError::from)
}

async fn check_router_weights(
    data: &NewTeamRequest,
    team_id: &str,
    settings: &TeamCreateSettings<'_>,
) -> Result<(), TeamCreateError> {
    let router_settings: Option<Json> = match data.team.router_settings.as_ref() {
        Some(entries) => Some(
            serde_json::to_value(entries)
                .and_then(serde_json::from_value)
                .map_err(|error| TeamCreateError::Failure(error.to_string()))?,
        ),
        None => None,
    };
    validate_settings_weights(
        router_settings.as_ref(),
        Some(team_id),
        settings.models,
        settings.configured,
    )
    .await
    .map_err(TeamCreateError::from)
}

pub(super) async fn create_alias(
    backend: &dyn TeamCreateBackend,
    data: &NewTeamRequest,
    facts: &CallerFacts,
    settings: &TeamCreateSettings<'_>,
) -> Result<Option<i64>, TeamCreateError> {
    let Some(aliases) = data.extra.model_aliases.as_ref() else {
        return Ok(None);
    };
    let actor = facts
        .id
        .as_deref()
        .filter(|user_id| !user_id.is_empty())
        .unwrap_or(settings.proxy_admin_name);
    backend.create_model_alias(aliases, actor).await.map(Some)
}

pub(super) async fn create_member_budget(
    data: &NewTeamRequest,
    ports: &TeamCreatePorts<'_>,
    fields: &mut BTreeMap<String, JsonData>,
) -> Result<(), TeamCreateError> {
    let limits = MemberBudgetLimits {
        team_member_budget: data.extra.team_member_budget,
        team_member_rpm_limit: data.extra.team_member_rpm_limit,
        team_member_tpm_limit: data.extra.team_member_tpm_limit,
        team_member_budget_duration: data.extra.team_member_budget_duration.clone(),
    };
    if !should_create_budget(&limits) {
        return Ok(());
    }
    let supplied = supplied_fields(data);
    // ast-grep-ignore: no-long-names - LiteLLM names this method
    create_team_member_budget_table(
        ports.budget_writes,
        ports.budget_ids,
        fields,
        NewTeamMemberBudget {
            team_alias: data.team.team_alias.as_deref(),
            team_budget_duration: data.team.budget_duration.as_deref(),
            limits,
            supplied: &supplied,
        },
    )
    .await
    .map_err(TeamCreateError::from)
}

fn supplied_fields(data: &NewTeamRequest) -> BTreeSet<String> {
    match &data.raw {
        JsonData::Object(fields) => fields.keys().cloned().collect(),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => BTreeSet::new(),
    }
}

pub(super) fn caller_facts(caller: &UserAPIKeyAuth) -> Result<CallerFacts, TeamCreateError> {
    serde_json::to_value(caller)
        .and_then(serde_json::from_value)
        .map_err(|error| TeamCreateError::Failure(error.to_string()))
}

pub(super) fn schedule_audit(
    audit: &dyn TeamCreateAudit,
    snapshot: &Snapshot,
    team: &LiteLLMTeamTable,
    call: &TeamCreateCall<'_>,
    settings: &TeamCreateSettings<'_>,
) -> Result<(), TeamCreateError> {
    if !audit.is_enabled() {
        return Ok(());
    }
    let after_value = snapshot
        .with_roster(&team.fields.base.members_with_roles)
        .encode()?;
    let logging = LoggingCaller::from_auth(call.caller)
        .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
    let identity = logging.identity();
    audit.schedule(&TeamCreateAuditEntry {
        object_id: team.fields.base.team_id.as_str(),
        after_value: &after_value,
        litellm_changed_by: call.litellm_changed_by,
        caller: &identity,
        litellm_proxy_admin_name: Some(settings.proxy_admin_name),
    });
    Ok(())
}
