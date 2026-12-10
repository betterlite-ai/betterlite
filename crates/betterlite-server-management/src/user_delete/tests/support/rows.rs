use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use secrecy::SecretString;
use serde_json::json;

use crate::user_delete::hook::CreatedUser;

pub fn user(user_id: &str) -> LiteLLMUserTable {
    serde_json::from_value(json!({
        "user_id": user_id,
        "user_email": format!("{user_id}@example.com"),
    }))
    .expect("a user row")
}

pub fn user_with_teams(user_id: &str, teams: &[&str]) -> LiteLLMUserTable {
    serde_json::from_value(json!({
        "user_id": user_id,
        "user_email": format!("{user_id}@example.com"),
        "teams": teams,
    }))
    .expect("a user row")
}

pub fn team(team_id: &str, roster: &[&str]) -> LiteLLMTeamTable {
    let members: Vec<_> = roster
        .iter()
        .map(|user_id| json!({ "user_id": user_id, "role": "user" }))
        .collect();
    serde_json::from_value(json!({
        "team_id": team_id,
        "members_with_roles": members,
    }))
    .expect("a team row")
}

pub fn key(token: &str, user_id: &str) -> LiteLLMVerificationToken {
    serde_json::from_value(json!({
        "token": token,
        "user_id": user_id,
        "key_name": format!("name-{token}"),
    }))
    .expect("a key row")
}

// UserAPIKeyAuth::construct hashes an sk- api key, the way LiteLLM's validator does
pub fn auth(user_id: Option<&str>, user_role: &str) -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(user_id) = user_id {
        fields.insert(
            String::from("user_id"),
            JsonData::String(user_id.to_owned()),
        );
    }
    fields.insert(
        String::from("user_role"),
        JsonData::String(user_role.to_owned()),
    );
    fields.insert(
        String::from("api_key"),
        JsonData::String(String::from("sk-caller")),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("a caller auth")
}

pub fn created_user(user_id: &str) -> CreatedUser {
    CreatedUser {
        token: Some(SecretString::from("sk-invited")),
        spend: None,
        max_budget: None,
        user_id: Some(user_id.to_owned()),
        user_email: Some(format!("{user_id}@example.com")),
        team_id: None,
        key_alias: None,
    }
}
