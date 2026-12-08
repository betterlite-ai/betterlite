use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_server_management::member_router_writes::dependencies::{
    MemberCatalog, MemberRouterServices,
};
use betterlite_server_management::member_router_writes::fixtures::scenario::input::ProjectInput;
use betterlite_server_management::member_router_writes::fixtures::wiring::{
    admission, keyless_cipher, model_context,
};
use betterlite_server_management::member_router_writes::fixtures::{
    TeamSpec, catalog, deployment, membership_row, organization_row, project_row, team,
};
use betterlite_server_management::model_write_fields::error::{Detail, Rejection};

use crate::auto_router_access::error::AutoRouterAccessError;
use crate::auto_router_access::{AutoRouterServices, authorize_member_auto_router_inference};

use super::input::Scenario;
use super::lookups::world;
use super::outcome::{ErrorView, Outcome};

#[derive(Debug, thiserror::Error)]
pub enum ScenarioError {
    #[error(transparent)]
    Access(#[from] AutoRouterAccessError),
    #[error(transparent)]
    Row(#[from] serde_json::Error),
    #[error(transparent)]
    Deployment(#[from] InvalidDeployment),
}

pub(super) struct Rows {
    pub(super) team: JsonData,
    pub(super) membership: Option<LiteLLMTeamMembership>,
    pub(super) organization: Option<String>,
    pub(super) project: Option<String>,
    pub(super) catalog: DeploymentCatalog,
}

// an allowed inference, the HTTPException a refusal becomes, or the internal error a read failure raises
pub async fn run_scenario(scenario: &Scenario) -> Result<Outcome, ScenarioError> {
    let rows = load_rows(scenario)?;
    let world = world(scenario, &rows);
    let global_aliases = BTreeMap::new();
    let model_view = model_context(&global_aliases);
    let admission = admission(&model_view);
    let group_aliases = AliasMap::default();
    let routing_groups = RoutingGroupIndex::default();
    let provider = |_model: &str| -> Option<String> { None };
    let cipher = keyless_cipher();
    let dependencies = MemberRouterServices {
        objects: None,
        admission: &admission,
        catalog: MemberCatalog {
            catalog: &rows.catalog,
            model_group_alias: &group_aliases,
            routing_groups: &routing_groups,
            inferred_provider: &provider,
        },
        lookup: None,
        cipher: &cipher,
    };
    let services = AutoRouterServices {
        teams: &world.teams,
        memberships: &world.memberships,
        organizations: &world.organizations,
        dependencies: &dependencies,
        now: 0.0_f64,
    };
    let result = authorize_member_auto_router_inference(
        scenario.deployment.as_ref(),
        &scenario.request_kwargs,
        &services,
    )
    .await;
    outcome_of(result)
}

fn load_rows(scenario: &Scenario) -> Result<Rows, ScenarioError> {
    let table = team_table(scenario)?;
    let encoded = serde_json::to_string(&table)?;
    let team_json: JsonData = serde_json::from_str(&encoded)?;
    let organization = organization_rows(scenario)?;
    let project = scenario.project.as_ref().map(project_of).transpose()?;
    let organization_json = organization
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let project_json = project.as_ref().map(serde_json::to_string).transpose()?;
    Ok(Rows {
        team: team_json,
        membership: membership_rows(scenario)?,
        organization: organization_json,
        project: project_json,
        catalog: catalog_of(scenario)?,
    })
}

fn catalog_of(scenario: &Scenario) -> Result<DeploymentCatalog, ScenarioError> {
    let mut specs = Vec::with_capacity(scenario.catalog.len());
    for model in &scenario.catalog {
        specs.push(deployment(&model.model_name, &model.model)?);
    }
    Ok(catalog(specs))
}

fn team_table(scenario: &Scenario) -> Result<LiteLLMTeamTable, ScenarioError> {
    let members: Vec<&str> = scenario.team.members.iter().map(String::as_str).collect();
    let models: Vec<&str> = scenario.team.models.iter().map(String::as_str).collect();
    let permissions: Option<Vec<&str>> = scenario
        .team
        .permissions
        .as_ref()
        .map(|values| values.iter().map(String::as_str).collect());
    let aliases: Vec<(&str, &str)> = scenario
        .team
        .aliases
        .iter()
        .map(|(alias, target)| (alias.as_str(), target.as_str()))
        .collect();
    Ok(team(&TeamSpec {
        team_id: &scenario.team.team_id,
        models: &models,
        members: &members,
        permissions: permissions.as_deref(),
        blocked: scenario.team.blocked,
        organization_id: scenario.team.organization_id.as_deref(),
        aliases: &aliases,
    })?)
}

fn membership_rows(scenario: &Scenario) -> Result<Option<LiteLLMTeamMembership>, ScenarioError> {
    match &scenario.membership {
        None => Ok(None),
        Some(input) => {
            let allowed: Option<Vec<&str>> = input
                .allowed
                .as_ref()
                .map(|values| values.iter().map(String::as_str).collect());
            Ok(Some(membership_row(
                &input.user_id,
                &input.team_id,
                allowed.as_deref(),
            )?))
        }
    }
}

fn organization_rows(scenario: &Scenario) -> Result<Option<OrganizationTable>, ScenarioError> {
    let Some(input) = &scenario.organization else {
        return Ok(None);
    };
    let models: Vec<&str> = input.models.iter().map(String::as_str).collect();
    Ok(Some(organization_row(&input.organization_id, &models)?))
}

fn project_of(input: &ProjectInput) -> Result<ProjectTable, ScenarioError> {
    Ok(project_row(
        &input.project_id,
        input.team_id.as_deref(),
        input.blocked,
        &input.models,
    )?)
}

fn outcome_of(result: Result<(), AutoRouterAccessError>) -> Result<Outcome, ScenarioError> {
    match result {
        Ok(()) => Ok(Outcome::Ok),
        Err(error) => error.rejection().map_or_else(
            || Err(ScenarioError::Access(error)),
            |rejection| {
                Ok(Outcome::Failed {
                    error: error_view(&rejection),
                })
            },
        ),
    }
}

fn error_view(rejection: &Rejection) -> ErrorView {
    let status = rejection.status.as_u16();
    match &rejection.detail {
        Detail::Message(message) | Detail::Error(message) => ErrorView {
            status,
            message: message.clone(),
            error_type: None,
            param: None,
            code: None,
        },
        Detail::Proxy(exception) => ErrorView {
            status,
            message: exception.message.clone(),
            error_type: Some(exception.error_type.clone()),
            param: exception.param.clone(),
            code: Some(exception.code.clone()),
        },
    }
}
