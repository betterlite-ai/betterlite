use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::member_router_writes::fixtures::scenario::input::{
    MembershipInput, ModelInput, OrganizationInput, ProjectInput, TeamInput,
};
use serde::{Deserialize, Serialize};

// one inference check with the request kwargs, the deployment row, the team rows and the failure to inject
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub request_kwargs: JsonObject,
    #[serde(default)]
    pub deployment: Option<JsonObject>,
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
    #[serde(default = "default_database")]
    pub database: bool,
}

const fn default_database() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureInput {
    #[default]
    None,
    TeamNotFound,
    TeamUnavailable,
    Membership,
    Organization,
    Project,
    Pending,
}
