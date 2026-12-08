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
const INFO_FIELDS: [&str; 2] = ["id", "team_id"];
const CONFIG_FIELD: &str = "complexity_router_config";
const DEFAULT_MODEL_FIELD: &str = "complexity_router_default_model";

#[must_use]
pub fn text(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(text)) => Some(text.as_str()),
        None | Some(_) => None,
    }
}

#[must_use]
pub fn object(value: Option<&Json>) -> Option<&JsonObject> {
    match value {
        Some(Json::Object(fields)) => Some(fields),
        None | Some(_) => None,
    }
}

#[must_use]
pub fn outside(set: &BTreeSet<String>, allowed: &[&str]) -> bool {
    set.iter().any(|field| !allowed.contains(&field.as_str()))
}

#[must_use]
pub fn config_of(params: &JsonObject) -> Option<Json> {
    params
        .get(CONFIG_FIELD)
        .filter(|value| !matches!(value, Json::Null))
        .cloned()
}

#[must_use]
pub fn default_model_of(params: &JsonObject) -> Option<String> {
    text(params.get(DEFAULT_MODEL_FIELD)).map(str::to_owned)
}

// ModelInfo records an id on every write, so "id" is in fields_set even when the body omitted it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoSet {
    pub fields_set: BTreeSet<String>,
    pub id: Option<String>,
    pub team_id: Option<String>,
}

impl InfoSet {
    #[must_use]
    pub fn parse(fields: &JsonObject) -> Self {
        let mut set: BTreeSet<String> = fields.keys().cloned().collect();
        set.insert("id".to_owned());
        let id = match fields.get("id") {
            Some(Json::Text(text)) => Some(text.clone()),
            Some(Json::Number(number)) if number.is_i64() || number.is_u64() => {
                Some(number.to_string())
            }
            None | Some(_) => None,
        };
        Self {
            fields_set: set,
            id,
            team_id: text(fields.get("team_id")).map(str::to_owned),
        }
    }

    #[must_use]
    pub fn changes_restricted_fields(&self) -> bool {
        outside(&self.fields_set, &INFO_FIELDS)
    }
}

#[must_use]
pub fn info_of(body: &JsonObject) -> Option<InfoSet> {
    object(body.get("model_info")).map(InfoSet::parse)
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
        let updated_at = match row.get("updated_at") {
            None | Some(Json::Null) => None,
            Some(value) => {
                let encoded = serde_json::to_string(value).map_err(MemberRouterError::Row)?;
                Some(serde_json::from_str::<Timestamp>(&encoded).map_err(MemberRouterError::Row)?)
            }
        };
        Ok(Self {
            model_name,
            params: object(row.get("litellm_params"))
                .cloned()
                .unwrap_or_default(),
            info: object(row.get("model_info")).cloned().unwrap_or_default(),
            created_by: text(row.get("created_by")).map(str::to_owned),
            updated_at,
        })
    }

    #[must_use]
    pub fn info_id(&self) -> Option<String> {
        InfoSet::parse(&self.info).id
    }

    #[must_use]
    pub fn team_public_name(&self) -> Option<String> {
        text(self.info.get("team_public_model_name")).map(str::to_owned)
    }
}
