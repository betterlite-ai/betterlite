use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::routing_groups::index::RoutingGroupIndex;

use crate::member_router_writes::body::text;
use crate::member_router_writes::caller::MemberRouterCaller;
use crate::member_router_writes::dependencies::{
    DependencyObjectRows, MemberCatalog, MemberRouterServices,
};
use crate::member_router_writes::error::MemberRouterError;
use crate::member_router_writes::fixtures::wiring::{
    ObjectsFailure, ObjectsPort, admission, keyless_cipher, model_context,
};
use crate::member_router_writes::fixtures::{
    TeamSpec, caller, catalog, deployment, membership_row, organization_row, project_row, team,
};
use crate::member_router_writes::{
    MemberAutoRouterWrite, MemberRouterWriteRequest, authorize_member_router_write,
};
use crate::model_write_fields::error::{Detail, Rejection};

use super::input::{FailureInput, ProjectInput, Scenario, WriteInput};
use super::outcome::{ErrorView, GrantView, Outcome};

#[derive(Debug, thiserror::Error)]
pub enum ScenarioError {
    #[error(transparent)]
    Member(#[from] MemberRouterError),
    #[error(transparent)]
    Row(#[from] serde_json::Error),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Deployment(#[from] InvalidDeployment),
}

fn catalog_of(scenario: &Scenario) -> Result<DeploymentCatalog, ScenarioError> {
    let mut specs = Vec::with_capacity(scenario.catalog.len());
    for model in &scenario.catalog {
        specs.push(deployment(&model.model_name, &model.model)?);
    }
    Ok(catalog(specs))
}

const fn write_request(write: &WriteInput) -> MemberRouterWriteRequest<'_> {
    match write {
        WriteInput::Create { deployment } => MemberRouterWriteRequest::Create(deployment),
        WriteInput::Update { patch, existing } => {
            MemberRouterWriteRequest::Update { patch, existing }
        }
    }
}

fn outcome_of(
    result: Result<MemberAutoRouterWrite, MemberRouterError>,
) -> Result<Outcome, ScenarioError> {
    match result {
        Ok(grant) => Ok(Outcome::Ok {
            grant: grant_view(&grant)?,
        }),
        Err(error) => error.rejection().map_or_else(
            || Err(ScenarioError::Member(error)),
            |rejection| {
                Ok(Outcome::Failed {
                    error: error_view(&rejection),
                })
            },
        ),
    }
}

pub async fn run_scenario(scenario: &Scenario) -> Result<Outcome, ScenarioError> {
    let auth = caller(&scenario.caller)?;
    let table = team_table(scenario)?;
    let membership = membership_rows(scenario)?;
    let organization = organization_rows(scenario)?;
    let project = scenario.project.as_ref().map(project_of).transpose()?;
    let catalog = catalog_of(scenario)?;
    let objects: &dyn DependencyObjectRows = &ObjectsPort {
        membership,
        organization,
        project,
        failure: failure_of(scenario.failure),
    };
    let global_aliases = BTreeMap::new();
    let model_view = model_context(&global_aliases);
    let admission = admission(&model_view);
    let group_aliases = AliasMap::default();
    let routing_groups = RoutingGroupIndex::default();
    let provider = |_model: &str| -> Option<String> { None };
    let member_catalog = MemberCatalog {
        catalog: &catalog,
        model_group_alias: &group_aliases,
        routing_groups: &routing_groups,
        inferred_provider: &provider,
    };
    let cipher = keyless_cipher();
    let services = MemberRouterServices {
        objects: scenario.objects.then_some(objects),
        admission: &admission,
        catalog: member_catalog,
        lookup: None,
        cipher: &cipher,
    };
    let request = write_request(&scenario.write);
    outcome_of(authorize_member_router_write(&auth, &table, &request, &services).await)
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

const fn failure_of(failure: FailureInput) -> ObjectsFailure {
    match failure {
        FailureInput::None => ObjectsFailure::None,
        FailureInput::Membership => ObjectsFailure::Membership,
        FailureInput::Organization => ObjectsFailure::Organization,
        FailureInput::Project => ObjectsFailure::Project,
        FailureInput::Pending => ObjectsFailure::Pending,
    }
}

fn grant_view(grant: &MemberAutoRouterWrite) -> Result<GrantView, ScenarioError> {
    let actor = MemberRouterCaller::read(&grant.actor)?;
    let mut tiers = BTreeMap::new();
    if let Some(Json::Object(configured)) = grant.config.get("tiers") {
        for (tier, value) in configured {
            tiers.insert(tier.clone(), tier_models(value));
        }
    }
    Ok(GrantView {
        team_id: grant.team_id.clone(),
        model_id: grant.model_id.clone(),
        public_name: grant.public_name.clone(),
        default_model: grant.default_model.clone(),
        actor_user_id: actor.user_id,
        tiers,
        classifier_type: text(grant.config.get("classifier_type"))
            .unwrap_or_default()
            .to_owned(),
        semantic_keyword_matching: matches!(
            grant.config.get("semantic_keyword_matching"),
            Some(Json::Bool(true))
        ),
    })
}

// a tier holds one model or a pool, and the view always lists them
fn tier_models(value: &Json) -> Vec<String> {
    match value {
        Json::Text(model) => vec![model.clone()],
        Json::List(items) => items
            .iter()
            .filter_map(|item| match item {
                Json::Text(model) => Some(model.clone()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_) => Vec::new(),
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
