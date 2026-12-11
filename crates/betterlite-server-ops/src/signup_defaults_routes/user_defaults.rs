use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::proxy_request_contracts::user::NewUserTeams;
use serde::{Deserialize, Serialize};
use serde_with::{DefaultOnNull, serde_as};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignupRole {
    ProxyAdmin,
    ProxyAdminViewer,
    InternalUser,
    #[default]
    InternalUserViewer,
}

#[serde_as]
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefaultInternalUserParams {
    #[serde_as(as = "DefaultOnNull")]
    pub user_role: SignupRole,
    pub max_budget: Option<Amount>,
    pub budget_duration: Option<String>,
    pub models: Option<Vec<String>>,
    pub teams: Option<NewUserTeams>,
}
