use std::collections::BTreeMap;

use betterlite_models::model_registration::JsonObject;
use serde::{Deserialize, Serialize};

// one member write with the caller, the team rows, the catalog and the failure the caller wants to see
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub caller: JsonObject,
    #[serde(default)]
    pub team: TeamInput,
    #[serde(default)]
    pub membership: Option<MembershipInput>,
    #[serde(default)]
    pub organization: Option<OrganizationInput>,
    #[serde(default)]
    pub project: Option<ProjectInput>,
    #[serde(default)]
    pub catalog: Vec<ModelInput>,
    #[serde(default)]
    pub failure: FailureInput,
    #[serde(default = "default_objects")]
    pub objects: bool,
    pub write: WriteInput,
}

const fn default_objects() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TeamInput {
    #[serde(default = "default_team_id")]
    pub team_id: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub members: Vec<String>,
    #[serde(default = "default_permissions")]
    pub permissions: Option<Vec<String>>,
    #[serde(default)]
    pub blocked: bool,
    #[serde(default)]
    pub organization_id: Option<String>,
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
}

fn default_team_id() -> String {
    "team-1".to_owned()
}

fn default_permissions() -> Option<Vec<String>> {
    Some(vec!["/auto_router/manage".to_owned()])
}

impl Default for TeamInput {
    fn default() -> Self {
        Self {
            team_id: default_team_id(),
            models: Vec::new(),
            members: Vec::new(),
            permissions: default_permissions(),
            blocked: false,
            organization_id: None,
            aliases: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipInput {
    pub user_id: String,
    pub team_id: String,
    #[serde(default)]
    pub allowed: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OrganizationInput {
    pub organization_id: String,
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectInput {
    pub project_id: String,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub blocked: bool,
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelInput {
    pub model_name: String,
    pub model: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureInput {
    #[default]
    None,
    Membership,
    Organization,
    Project,
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WriteInput {
    Create {
        deployment: JsonObject,
    },
    Update {
        patch: JsonObject,
        existing: JsonObject,
    },
}
