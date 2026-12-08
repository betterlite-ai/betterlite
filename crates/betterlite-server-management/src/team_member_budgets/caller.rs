use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use secrecy::SecretString;
use serde::Deserialize;

use super::error::TeamMemberBudgetError;

// the UserAPIKeyAuth fields the audit record reads, taken once from the key's serde form
#[derive(Deserialize)]
struct CallerFields {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    api_key: Option<SecretString>,
    #[serde(default)]
    metadata: Option<JsonValue>,
    #[serde(default)]
    team_metadata: Option<JsonValue>,
}

pub fn caller_identity(auth: &UserAPIKeyAuth) -> Result<CallerIdentity, TeamMemberBudgetError> {
    let fields: CallerFields = serde_json::to_value(auth)
        .and_then(serde_json::from_value)
        .map_err(TeamMemberBudgetError::Caller)?;
    Ok(CallerIdentity {
        user_id: fields.user_id,
        api_key: fields.api_key,
        metadata: fields.metadata,
        team_metadata: fields.team_metadata,
    })
}

#[must_use]
pub fn forbidden_detail(team_id: &str) -> String {
    format!(
        "Call not allowed. User not proxy admin OR team admin OR org admin for this team. route='/management/v1/teams/{team_id}/members/bulk_update'"
    )
}
