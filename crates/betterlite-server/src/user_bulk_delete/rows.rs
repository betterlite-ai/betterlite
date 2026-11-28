use serde::Deserialize;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct OrganizationGrant {
    pub user_id: String,
    pub organization_id: String,
    #[serde(default)]
    pub user_role: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TeamMembershipRow {
    pub user_id: String,
    pub team_id: String,
}
