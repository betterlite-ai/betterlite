use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use serde::Deserialize;

use crate::team_state::error::TeamStateError;

// The UserAPIKeyAuth fields these routes read, taken from the key's serde projection
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Caller {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub user_email: Option<String>,
    #[serde(default)]
    pub user_role: Option<UserRole>,
}

impl Caller {
    pub fn from_auth(auth: &UserAPIKeyAuth) -> Result<Self, TeamStateError> {
        serde_json::to_value(auth)
            .and_then(serde_json::from_value)
            .map_err(|_error| TeamStateError::internal())
    }
}
