use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use secrecy::ExposeSecret as _;
use subtle::ConstantTimeEq as _;

use crate::user_info::error::UserInfoError;

pub const UI_SESSION_TOKEN_TEAM_ID: &str = "litellm-dashboard";

pub struct KeyOptions<'hash> {
    pub master_key_hash: Option<&'hash str>,
    pub disable_master_key_return: bool,
}

// _process_keys_for_user_info: drop the master and UI-session rows, then resolve each team alias
pub fn process_keys(
    keys: Option<&[LiteLLMVerificationToken]>,
    all_teams: Option<&[LiteLLMTeamTable]>,
    options: &KeyOptions<'_>,
) -> Result<Vec<JsonValue>, UserInfoError> {
    let Some(keys) = keys else {
        return Ok(Vec::new());
    };
    let mut returned = Vec::with_capacity(keys.len());
    for key in keys {
        if master_key_dropped(key, options) {
            continue;
        }
        if key.team_id.as_deref() == Some(UI_SESSION_TOKEN_TEAM_ID) {
            continue;
        }
        let mut value =
            serde_json::to_value(key).map_err(|error| UserInfoError::Build(error.to_string()))?;
        let JsonValue::Object(fields) = &mut value else {
            return Err(UserInfoError::Build(String::from(
                "the stored key row is not a JSON object",
            )));
        };
        match fields.get("team_id").and_then(JsonValue::as_str) {
            Some(team_id) if team_id != UI_SESSION_TOKEN_TEAM_ID => {
                let alias = all_teams
                    .unwrap_or_default()
                    .iter()
                    .find(|team| team.fields.base.team_id == team_id)
                    .and_then(|team| team.fields.base.team_alias.clone());
                match alias {
                    Some(alias) => {
                        fields.insert(String::from("team_alias"), JsonValue::String(alias));
                    }
                    None => {
                        fields.insert(String::from("team_alias"), JsonValue::Null);
                    }
                }
            }
            Some(_) | None => {
                fields.insert(
                    String::from("team_alias"),
                    JsonValue::String(String::from("None")),
                );
            }
        }
        returned.push(value);
    }
    Ok(returned)
}

// key.token == litellm_master_key_hash and disable_master_key_return is True
fn master_key_dropped(key: &LiteLLMVerificationToken, options: &KeyOptions<'_>) -> bool {
    if !options.disable_master_key_return {
        return false;
    }
    match (key.token.as_ref(), options.master_key_hash) {
        (Some(token), Some(hash)) => {
            bool::from(token.expose_secret().as_bytes().ct_eq(hash.as_bytes()))
        }
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
    }
}
