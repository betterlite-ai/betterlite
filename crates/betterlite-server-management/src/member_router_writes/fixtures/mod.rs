use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use serde::Serialize;

pub mod scenario;
pub mod wiring;

// the caller travels as JSON text because AuthInput reads the key's serde map, not our JsonObject
pub fn caller(json: &JsonObject) -> Result<UserAPIKeyAuth, AuthError> {
    let encoded = serde_json::to_string(json).map_err(AuthError::Json)?;
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(&encoded).map_err(AuthError::Json)?;
    UserAPIKeyAuth::construct(AuthInput::Dict(fields))
}

#[derive(Serialize)]
struct MemberWire<'wire> {
    user_id: &'wire str,
    role: &'wire str,
}

#[derive(Serialize)]
struct ModelTableWire<'wire> {
    model_aliases: BTreeMap<&'wire str, &'wire str>,
    created_by: &'wire str,
    updated_by: &'wire str,
}

#[derive(Serialize)]
struct TeamWire<'wire> {
    team_id: &'wire str,
    #[serde(skip_serializing_if = "Option::is_none")]
    organization_id: Option<&'wire str>,
    models: Vec<&'wire str>,
    members_with_roles: Vec<MemberWire<'wire>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    team_member_permissions: Option<Vec<&'wire str>>,
    blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_model_table: Option<ModelTableWire<'wire>>,
}

pub struct TeamSpec<'spec> {
    pub team_id: &'spec str,
    pub models: &'spec [&'spec str],
    pub members: &'spec [&'spec str],
    pub permissions: Option<&'spec [&'spec str]>,
    pub blocked: bool,
    pub organization_id: Option<&'spec str>,
    pub aliases: &'spec [(&'spec str, &'spec str)],
}

impl Default for TeamSpec<'_> {
    fn default() -> Self {
        Self {
            team_id: "team-1",
            models: &[],
            members: &[],
            permissions: Some(&["/auto_router/manage"]),
            blocked: false,
            organization_id: None,
            aliases: &[],
        }
    }
}

pub fn team(spec: &TeamSpec<'_>) -> Result<LiteLLMTeamTable, serde_json::Error> {
    let members = spec
        .members
        .iter()
        .map(|user_id| MemberWire {
            user_id,
            role: "user",
        })
        .collect();
    let table = (!spec.aliases.is_empty()).then(|| ModelTableWire {
        model_aliases: spec.aliases.iter().copied().collect(),
        created_by: "fixture",
        updated_by: "fixture",
    });
    let wire = TeamWire {
        team_id: spec.team_id,
        organization_id: spec.organization_id,
        models: spec.models.to_vec(),
        members_with_roles: members,
        team_member_permissions: spec.permissions.map(<[&str]>::to_vec),
        blocked: spec.blocked,
        litellm_model_table: table,
    };
    serde_json::from_str(&serde_json::to_string(&wire)?)
}

#[derive(Serialize)]
struct MembershipWire<'wire> {
    user_id: &'wire str,
    team_id: &'wire str,
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_budget_table: Option<BudgetWire<'wire>>,
}

#[derive(Serialize)]
struct BudgetWire<'wire> {
    allowed_models: Vec<&'wire str>,
}

pub fn membership_row(
    user_id: &str,
    team_id: &str,
    allowed: Option<&[&str]>,
) -> Result<LiteLLMTeamMembership, serde_json::Error> {
    let budget = allowed.map(|models| BudgetWire {
        allowed_models: models.to_vec(),
    });
    serde_json::from_str(&serde_json::to_string(&MembershipWire {
        user_id,
        team_id,
        litellm_budget_table: budget,
    })?)
}

#[derive(Serialize)]
struct OrganizationWire<'wire> {
    organization_id: &'wire str,
    budget_id: &'wire str,
    created_by: &'wire str,
    updated_by: &'wire str,
    models: Vec<&'wire str>,
}

pub fn organization_row(
    organization_id: &str,
    models: &[&str],
) -> Result<OrganizationTable, serde_json::Error> {
    serde_json::from_str(&serde_json::to_string(&OrganizationWire {
        organization_id,
        budget_id: "budget-1",
        created_by: "fixture",
        updated_by: "fixture",
        models: models.to_vec(),
    })?)
}

#[derive(Serialize)]
struct ProjectWire<'wire> {
    project_id: &'wire str,
    #[serde(skip_serializing_if = "Option::is_none")]
    team_id: Option<&'wire str>,
    blocked: bool,
    models: &'wire [String],
}

pub fn project_row(
    project_id: &str,
    team_id: Option<&str>,
    blocked: bool,
    models: &[String],
) -> Result<ProjectTable, serde_json::Error> {
    let encoded = serde_json::to_vec(&ProjectWire {
        project_id,
        team_id,
        blocked,
        models,
    })?;
    serde_json::from_slice(&encoded)
}

pub fn deployment(model_name: &str, model: &str) -> Result<DeploymentSpec, InvalidDeployment> {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    params.insert("api_key".to_owned(), Json::Text("sk-probe".to_owned()));
    DeploymentSpec::new(
        model_name.to_owned(),
        params,
        JsonObject::new(),
        JsonObject::new(),
        || "generated-id".to_owned(),
    )
}

#[must_use]
pub fn catalog(specs: Vec<DeploymentSpec>) -> DeploymentCatalog {
    let mut catalog = DeploymentCatalog::default();
    for spec in specs {
        catalog.push(spec);
    }
    catalog
}
