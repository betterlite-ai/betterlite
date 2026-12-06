use std::collections::BTreeSet;

use betterlite_models::decisions::Json;
use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use thiserror::Error;

// the fields AccessGroupUpdateRequest.model_dump(exclude_unset=True) can carry
pub const UPDATE_FIELDS: [&str; 7] = [
    "access_group_name",
    "description",
    "access_model_names",
    "access_mcp_server_ids",
    "access_agent_ids",
    "assigned_team_ids",
    "assigned_key_ids",
];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AccessGroupCreateRequest {
    pub access_group_name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub access_model_names: Option<Vec<String>>,
    #[serde(default)]
    pub access_mcp_server_ids: Option<Vec<String>>,
    #[serde(default)]
    pub access_agent_ids: Option<Vec<String>>,
    #[serde(default)]
    pub assigned_team_ids: Option<Vec<String>>,
    #[serde(default)]
    pub assigned_key_ids: Option<Vec<String>>,
}

// Pydantic's exclude_unset sees a null field as set and an absent one as unset, so presence is kept beside the values
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessGroupUpdateRequest {
    pub access_group_name: Option<String>,
    pub description: Option<String>,
    pub access_model_names: Option<Vec<String>>,
    pub access_mcp_server_ids: Option<Vec<String>>,
    pub access_agent_ids: Option<Vec<String>>,
    pub assigned_team_ids: Option<Vec<String>>,
    pub assigned_key_ids: Option<Vec<String>>,
    pub fields_set: BTreeSet<String>,
}

#[derive(Debug, Error)]
pub enum AccessGroupRequestError {
    #[error("{message}")]
    Validation { message: String },
    #[error("the request body is not a JSON object")]
    NotAnObject,
}

impl AccessGroupUpdateRequest {
    pub fn from_value(value: &Json) -> Result<Self, AccessGroupRequestError> {
        let Json::Object(fields) = value else {
            return Err(AccessGroupRequestError::NotAnObject);
        };
        let mut request = Self {
            access_group_name: optional_text(fields.get("access_group_name"), "access_group_name")?,
            description: optional_text(fields.get("description"), "description")?,
            access_model_names: optional_text_list(
                fields.get("access_model_names"),
                "access_model_names",
            )?,
            access_mcp_server_ids: optional_text_list(
                fields.get("access_mcp_server_ids"),
                "access_mcp_server_ids",
            )?,
            access_agent_ids: optional_text_list(
                fields.get("access_agent_ids"),
                "access_agent_ids",
            )?,
            assigned_team_ids: optional_text_list(
                fields.get("assigned_team_ids"),
                "assigned_team_ids",
            )?,
            assigned_key_ids: optional_text_list(
                fields.get("assigned_key_ids"),
                "assigned_key_ids",
            )?,
            fields_set: BTreeSet::new(),
        };
        for name in fields.keys() {
            if UPDATE_FIELDS.contains(&name.as_str()) {
                request.fields_set.insert(name.clone());
            }
        }
        Ok(request)
    }
}

fn optional_text(
    value: Option<&Json>,
    field: &str,
) -> Result<Option<String>, AccessGroupRequestError> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Json::Null => Ok(None),
        Json::Text(text) => Ok(Some(text.clone())),
        Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            Err(AccessGroupRequestError::Validation {
                message: format!("{field}: Input should be a valid string"),
            })
        }
    }
}

fn optional_text_list(
    value: Option<&Json>,
    field: &str,
) -> Result<Option<Vec<String>>, AccessGroupRequestError> {
    match value {
        Some(Json::List(items)) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                let Json::Text(name) = item else {
                    return Err(AccessGroupRequestError::Validation {
                        message: format!("{field}: Input should be a valid list of strings"),
                    });
                };
                names.push(name.clone());
            }
            Ok(Some(names))
        }
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Err(AccessGroupRequestError::Validation {
                message: format!("{field}: Input should be a valid list of strings"),
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct AccessGroupResource {
    pub id: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccessGroupResponse {
    pub access_group_id: String,
    pub access_group_name: String,
    pub description: Option<String>,
    pub access_model_names: Vec<String>,
    pub access_mcp_server_ids: Vec<String>,
    pub access_agent_ids: Vec<String>,
    pub assigned_team_ids: Vec<String>,
    pub assigned_key_ids: Vec<String>,
    pub access_mcp_servers: Vec<AccessGroupResource>,
    pub access_agents: Vec<AccessGroupResource>,
    pub assigned_teams: Vec<AccessGroupResource>,
    pub assigned_keys: Vec<AccessGroupResource>,
    pub created_at: NaiveDateTime,
    pub created_by: Option<String>,
    pub updated_at: NaiveDateTime,
    pub updated_by: Option<String>,
}
