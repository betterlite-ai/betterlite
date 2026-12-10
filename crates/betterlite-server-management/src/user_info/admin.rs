use betterlite_config::sections::settings::JsonValue;

use crate::proxy_request_contracts::user::info::UserInfoResponse;
use crate::user_info::UserInfoRequest;
use crate::user_info::error::UserInfoError;
use crate::user_info::keys::process_keys;
use crate::user_info::metadata::json_of;
use crate::user_info::source::{AdminRows, UserInfoStore};

// _get_user_info_for_proxy_admin: one query for every team and key, then the admin's own row
pub async fn proxy_admin_info<Store>(
    store: &Store,
    request: &UserInfoRequest,
) -> Result<UserInfoResponse, UserInfoError>
where
    Store: UserInfoStore,
{
    let rows = store.admin_rows().await?;
    tracing::debug!("results_keys: {}", redacted_results_summary(&rows));
    let mut teams = rows.teams;
    teams.sort_by(|left, right| {
        left.fields
            .base
            .team_alias
            .as_deref()
            .unwrap_or("")
            .cmp(right.fields.base.team_alias.as_deref().unwrap_or(""))
    });
    let keys = process_keys(Some(&rows.keys), Some(&teams), &request.key_options())?;
    let admin_user_id = request.caller_id.clone();
    let user_info = match admin_user_id.as_deref() {
        Some(user_id) => match store.user(user_id).await? {
            Some(row) => Some(json_of(&row)?),
            None => None,
        },
        None => None,
    };
    let teams_json = teams
        .iter()
        .map(|team| {
            serde_json::to_value(team).map_err(|error| UserInfoError::Build(error.to_string()))
        })
        .collect::<Result<Vec<JsonValue>, UserInfoError>>()?;
    Ok(UserInfoResponse {
        user_id: admin_user_id,
        user_info,
        keys,
        teams: teams_json,
    })
}

// The raw row list LiteLLM debug-logs carries token hashes; this summary is what the log may hold.
#[must_use]
pub fn redacted_results_summary(rows: &AdminRows) -> String {
    let keys = rows.keys.len();
    let teams = rows.teams.len();
    format!("keys={keys}, teams={teams}")
}
