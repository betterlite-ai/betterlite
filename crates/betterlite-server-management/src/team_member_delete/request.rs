use serde::Deserialize;

use super::projection::MemberAddress;

// TeamMemberDeleteRequest: the domain accepts an absent team_id so the "No team id passed in"
// branch exists, while the route's wire type requires the field as pydantic does
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MemberDeleteInput {
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub user_email: Option<String>,
}

impl MemberDeleteInput {
    #[must_use]
    pub fn address(&self) -> MemberAddress {
        MemberAddress {
            user_id: self.user_id.clone(),
            user_email: self.user_email.clone(),
        }
    }
}
