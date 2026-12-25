use std::collections::BTreeSet;

use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::error::MemberRouterError;

pub const STRATEGY_PARAM_FIELDS: [&str; 3] = [
    "model",
    "complexity_router_config",
    "complexity_router_default_model",
];
pub const CREATE_TOP_FIELDS: [&str; 3] = ["model_name", "litellm_params", "model_info"];
pub const INFO_FIELDS: [&str; 2] = ["id", "team_id"];
pub const CONFIG_FIELD: &str = "complexity_router_config";
pub const DEFAULT_MODEL_FIELD: &str = "complexity_router_default_model";

#[must_use]
pub const fn text(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(text)) => Some(text.as_str()),
        None | Some(_) => None,
    }
}

#[must_use]
pub const fn object(value: Option<&Json>) -> Option<&JsonObject> {
    match value {
        Some(Json::Object(fields)) => Some(fields),
        None | Some(_) => None,
    }
}

// a request field: absent and null take the default, and a value of another type is refused
pub fn request_text<'json>(
    value: Option<&'json Json>,
    field: &str,
) -> Result<Option<&'json str>, MemberRouterError> {
    match value {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(MemberRouterError::invalid(field)),
    }
}

#[must_use]
pub fn config_of(params: &JsonObject) -> Option<Json> {
    params
        .get(CONFIG_FIELD)
        .filter(|value| !matches!(value, Json::Null))
        .cloned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoSet {
    pub fields_set: BTreeSet<String>,
    pub id: Option<String>,
    pub team_id: Option<String>,
}

// a request's model_info: absent and null are no info, a wrong type names the field instead of vanishing
pub fn request_info_set(value: Option<&Json>) -> Result<Option<InfoSet>, MemberRouterError> {
    let fields = match value {
        None | Some(Json::Null) => return Ok(None),
        Some(Json::Object(fields)) => fields,
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_)) => {
            return Err(MemberRouterError::invalid("model_info"));
        }
    };
    let id = fields.get("id");
    let known = matches!(id, None | Some(Json::Null | Json::Text(_)))
        || matches!(id, Some(Json::Number(number)) if number.is_i64() || number.is_u64());
    if !known {
        return Err(MemberRouterError::invalid("model_info.id"));
    }
    let team = fields.get("team_id");
    if team.is_some_and(|declared| !matches!(declared, Json::Null | Json::Text(_))) {
        return Err(MemberRouterError::invalid("model_info.team_id"));
    }
    Ok(Some(info_set(fields)))
}

// ModelInfo records an id on every write, so "id" is in fields_set even when the body omitted it
#[must_use]
pub fn info_set(fields: &JsonObject) -> InfoSet {
    let mut fields_set: BTreeSet<String> = fields.keys().cloned().collect();
    fields_set.insert("id".to_owned());
    InfoSet {
        fields_set,
        id: info_id(fields),
        team_id: text(fields.get("team_id")).map(str::to_owned),
    }
}

// ModelInfo keeps ids as text, and a numeric id from an older row reads as its digits
fn info_id(fields: &JsonObject) -> Option<String> {
    match fields.get("id") {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Number(number)) if number.is_i64() || number.is_u64() => {
            Some(number.to_string())
        }
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// the stored Deployment row as an update judges it: litellm_params and model_info stay as stored
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRow {
    pub model_name: String,
    pub params: JsonObject,
    pub info: JsonObject,
    pub created_by: Option<String>,
    pub updated_at: Option<Timestamp>,
}

impl StoredRow {
    pub fn parse(row: &JsonObject) -> Result<Self, MemberRouterError> {
        let model_name = text(row.get("model_name"))
            .ok_or_else(|| MemberRouterError::invalid("model_name"))?
            .to_owned();
        Ok(Self {
            params: object(row.get("litellm_params"))
                .cloned()
                .unwrap_or_default(),
            info: object(row.get("model_info")).cloned().unwrap_or_default(),
            created_by: text(row.get("created_by")).map(str::to_owned),
            updated_at: timestamp(row.get("updated_at"))?,
            model_name,
        })
    }
}

fn timestamp(value: Option<&Json>) -> Result<Option<Timestamp>, MemberRouterError> {
    match value {
        None | Some(Json::Null) => Ok(None),
        Some(present) => {
            let encoded = serde_json::to_string(present).map_err(MemberRouterError::Row)?;
            let stamp = serde_json::from_str(&encoded).map_err(MemberRouterError::Row)?;
            Ok(Some(stamp))
        }
    }
}
