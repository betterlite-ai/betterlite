use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use secrecy::SecretString;
use serde::Serialize;

use crate::user_delete::hook::CreatedUser;

#[derive(Serialize)]
struct UserJson<'row> {
    user_id: &'row str,
    user_email: String,
    teams: &'row [&'row str],
}

#[derive(Serialize)]
struct TeamJson<'row> {
    team_id: &'row str,
    members_with_roles: &'row [MemberJson<'row>],
}

#[derive(Serialize)]
struct MemberJson<'row> {
    user_id: &'row str,
    role: &'row str,
}

#[derive(Serialize)]
struct KeyJson<'row> {
    token: &'row str,
    user_id: &'row str,
    key_name: String,
}

fn user_value<'row>(user_id: &'row str, teams: &'row [&'row str]) -> UserJson<'row> {
    UserJson {
        user_id,
        user_email: format!("{user_id}@example.com"),
        teams,
    }
}

pub(crate) fn user(user_id: &str) -> LiteLLMUserTable {
    let value = serde_json::to_value(user_value(user_id, &[])).expect("the row source is JSON");
    serde_json::from_value(value).expect("a user row")
}

pub(crate) fn user_with_teams(user_id: &str, teams: &[&str]) -> LiteLLMUserTable {
    let value = serde_json::to_value(user_value(user_id, teams)).expect("the row source is JSON");
    serde_json::from_value(value).expect("a user row")
}

pub(crate) fn team(team_id: &str, roster: &[&str]) -> LiteLLMTeamTable {
    let members: Vec<MemberJson<'_>> = roster
        .iter()
        .map(|user_id| MemberJson {
            user_id: *user_id,
            role: "user",
        })
        .collect();
    let value = serde_json::to_value(TeamJson {
        team_id,
        members_with_roles: &members,
    })
    .expect("the team source is JSON");
    serde_json::from_value(value).expect("a team row")
}

pub(crate) fn key(token: &str, user_id: &str) -> LiteLLMVerificationToken {
    let value = serde_json::to_value(KeyJson {
        token,
        user_id,
        key_name: format!("name-{token}"),
    })
    .expect("the key source is JSON");
    serde_json::from_value(value).expect("a key row")
}

// UserAPIKeyAuth::construct hashes an sk- api key, the way LiteLLM's validator does
pub(crate) fn auth(user_id: Option<&str>, user_role: &str) -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(id) = user_id {
        fields.insert(String::from("user_id"), JsonData::String(id.to_owned()));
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

pub(crate) fn created_user(user_id: &str) -> CreatedUser {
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
