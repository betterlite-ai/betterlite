use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::user_repository::projection::user_record_to_model;

use super::world::CallerSpec;

pub fn team_from_json(value: &JsonData) -> Result<LiteLLMTeamTable, String> {
    let text = serde_json::to_string(value).map_err(|error| error.to_string())?;
    let record = TeamRecord::parse(text.as_bytes()).map_err(|error| error.to_string())?;
    let team = decode_team_record(record.as_ref()).map_err(|error| error.to_string())?;
    team.ok_or_else(|| String::from("a team row is required"))
}

pub fn key_from_json(value: &JsonData) -> Result<LiteLLMVerificationToken, String> {
    let text = serde_json::to_string(value).map_err(|error| error.to_string())?;
    decode_token_record(text.as_bytes()).map_err(|error| error.to_string())
}

pub fn user_from_json(value: &JsonData) -> Result<LiteLLMUserTable, String> {
    let user = user_record_to_model(Some(value)).map_err(|error| error.to_string())?;
    user.ok_or_else(|| String::from("a user row is required"))
}

pub fn caller_auth(spec: &CallerSpec) -> Result<UserAPIKeyAuth, String> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    insert(&mut fields, "user_id", spec.user_id.as_ref());
    insert(&mut fields, "user_role", spec.user_role.as_ref());
    insert(&mut fields, "api_key", spec.api_key.as_ref());
    insert(&mut fields, "team_id", spec.team_id.as_ref());
    if let Some(metadata) = &spec.metadata {
        fields.insert(String::from("metadata"), metadata.clone());
    }
    if let Some(metadata) = &spec.team_metadata {
        fields.insert(String::from("team_metadata"), metadata.clone());
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(|error| error.to_string())
}

fn insert(fields: &mut BTreeMap<String, JsonData>, name: &str, value: Option<&String>) {
    if let Some(value) = value {
        fields.insert(String::from(name), JsonData::String(value.clone()));
    }
}
