use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::{TypedValue, decode_group, to_json};
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;

use crate::proxy_request_contracts::ContractError;
use crate::proxy_request_contracts::user::NewUserRequest;

pub type Fields = BTreeMap<String, JsonData>;

#[derive(Debug, thiserror::Error)]
pub enum FieldError {
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error(transparent)]
    Contract(#[from] ContractError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub fn request_fields(request: &NewUserRequest) -> Result<Fields, FieldError> {
    let mut fields = request.base.project()?.resolved;
    fields.extend([
        ("max_budget".to_owned(), to_json(&request.max_budget)?),
        ("user_email".to_owned(), to_json(&request.user_email)?),
        ("user_alias".to_owned(), to_json(&request.user_alias)?),
        ("user_role".to_owned(), to_json(&request.user_role)?),
        ("teams".to_owned(), to_json(&request.teams)?),
        (
            "auto_create_key".to_owned(),
            JsonData::Bool(request.auto_create_key),
        ),
        (
            "send_invite_email".to_owned(),
            to_json(&request.send_invite_email)?,
        ),
        ("sso_user_id".to_owned(), to_json(&request.sso_user_id)?),
        ("organizations".to_owned(), to_json(&request.organizations)?),
    ]);
    Ok(fields)
}

pub fn response_fields(
    mut row: Fields,
    attached: Option<Vec<String>>,
) -> Result<Fields, FieldError> {
    let token = row
        .remove("token")
        .unwrap_or_else(|| JsonData::String(String::new()));
    row.remove("token_id");
    row.insert("key".to_owned(), token);
    if let Some(teams) = attached {
        row.insert("teams".to_owned(), to_json(&teams)?);
    }
    Ok(NewUserResponse::read(row)?.fields)
}

// The inherited key contract owns its validators; this response adds the user fields and defaults.
#[derive(Clone, serde::Serialize)]
#[serde(transparent)]
pub struct NewUserResponse {
    fields: Fields,
}

impl NewUserResponse {
    pub fn read(row: Fields) -> Result<Self, FieldError> {
        let user = response_user(&row)?;
        let teams: ResponseTeams = decode_group(&row)?;
        let missing_model_budget = !row.contains_key("model_max_budget");
        let key = GenerateKeyResponse::read(&TypedValue {
            json: JsonData::Object(row),
        })?;
        let mut response = key.project()?.resolved;
        response.extend([
            ("max_budget".to_owned(), to_json(&user.max_budget)?),
            ("user_email".to_owned(), to_json(&user.user_email)?),
            ("user_alias".to_owned(), to_json(&user.user_alias)?),
            ("user_role".to_owned(), to_json(&user.user_role)?),
            ("teams".to_owned(), to_json(&teams.teams)?),
        ]);
        if missing_model_budget {
            response.insert("model_max_budget".to_owned(), JsonData::Null);
        }
        Ok(Self { fields: response })
    }
}

fn response_user(row: &Fields) -> Result<NewUserRequest, FieldError> {
    let user_fields: Fields = ["max_budget", "user_email", "user_alias", "user_role"]
        .iter()
        .filter_map(|name| {
            row.get(*name)
                .map(|value| ((*name).to_owned(), value.clone()))
        })
        .collect();
    let user = NewUserRequest::from_value(&serde_json::to_value(user_fields)?)?;
    Ok(user)
}

#[derive(serde::Deserialize)]
struct ResponseTeams {
    teams: Option<Vec<JsonData>>,
}
