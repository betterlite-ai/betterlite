use serde::Deserialize;

// LiteLLM_OrganizationMembership's columns the batch reads, as the stored row carries them
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct OrganizationGrant {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub organization_id: Option<String>,
    #[serde(default)]
    pub user_role: Option<String>,
}

// LiteLLM_TeamMembership rows, which name a team a user belongs to besides the user's `teams` array
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TeamMembershipRow {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub team_id: Option<String>,
}
