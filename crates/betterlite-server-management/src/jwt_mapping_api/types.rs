use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use chrono::{DateTime, Utc};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestError {
    pub kind: &'static str,
    pub loc: Vec<String>,
    pub message: String,
}

fn field_loc(name: &'static str) -> Vec<String> {
    vec!["body".to_owned(), name.to_owned()]
}

fn require_string(
    fields: &BTreeMap<String, JsonData>,
    name: &'static str,
) -> Result<String, RequestError> {
    match fields.get(name) {
        None => Err(RequestError {
            kind: "missing",
            loc: field_loc(name),
            message: "Field required".to_owned(),
        }),
        Some(JsonData::String(text)) => Ok(text.clone()),
        Some(_) => Err(RequestError {
            kind: "string_type",
            loc: field_loc(name),
            message: "Input should be a valid string".to_owned(),
        }),
    }
}

fn optional_string(
    fields: &BTreeMap<String, JsonData>,
    name: &'static str,
) -> Result<Option<String>, RequestError> {
    match fields.get(name) {
        None | Some(JsonData::Null) => Ok(None),
        Some(JsonData::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(RequestError {
            kind: "string_type",
            loc: field_loc(name),
            message: "Input should be a valid string".to_owned(),
        }),
    }
}

fn optional_nullable_string(
    fields: &BTreeMap<String, JsonData>,
    name: &'static str,
) -> Result<Option<Option<String>>, RequestError> {
    match fields.get(name) {
        None => Ok(None),
        Some(JsonData::Null) => Ok(Some(None)),
        Some(JsonData::String(text)) => Ok(Some(Some(text.clone()))),
        Some(_) => Err(RequestError {
            kind: "string_type",
            loc: field_loc(name),
            message: "Input should be a valid string".to_owned(),
        }),
    }
}

fn optional_nullable_bool(
    fields: &BTreeMap<String, JsonData>,
    name: &'static str,
) -> Result<Option<Option<bool>>, RequestError> {
    match fields.get(name) {
        None => Ok(None),
        Some(JsonData::Null) => Ok(Some(None)),
        Some(JsonData::Bool(value)) => Ok(Some(Some(*value))),
        Some(_) => Err(RequestError {
            kind: "bool_type",
            loc: field_loc(name),
            message: "Input should be a valid boolean".to_owned(),
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateJwtMappingRequest {
    pub jwt_claim_name: String,
    pub jwt_claim_value: String,
    pub key: Option<String>,
    pub token: Option<String>,
    pub jwt_issuer: Option<String>,
    pub description: Option<String>,
}

pub fn create_request(
    fields: &BTreeMap<String, JsonData>,
) -> Result<CreateJwtMappingRequest, RequestError> {
    Ok(CreateJwtMappingRequest {
        jwt_claim_name: require_string(fields, "jwt_claim_name")?,
        jwt_claim_value: require_string(fields, "jwt_claim_value")?,
        key: optional_string(fields, "key")?,
        token: optional_string(fields, "token")?,
        jwt_issuer: optional_string(fields, "jwt_issuer")?,
        description: optional_string(fields, "description")?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateJwtMappingRequest {
    pub id: String,
    pub key: Option<String>,
    pub token: Option<String>,
    pub jwt_issuer: Option<Option<String>>,
    pub description: Option<Option<String>>,
    pub is_active: Option<Option<bool>>,
}

pub fn update_request(
    fields: &BTreeMap<String, JsonData>,
) -> Result<UpdateJwtMappingRequest, RequestError> {
    Ok(UpdateJwtMappingRequest {
        id: require_string(fields, "id")?,
        key: optional_string(fields, "key")?,
        token: optional_string(fields, "token")?,
        jwt_issuer: optional_nullable_string(fields, "jwt_issuer")?,
        description: optional_nullable_string(fields, "description")?,
        is_active: optional_nullable_bool(fields, "is_active")?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteJwtMappingRequest {
    pub id: String,
}

pub fn delete_request(
    fields: &BTreeMap<String, JsonData>,
) -> Result<DeleteJwtMappingRequest, RequestError> {
    Ok(DeleteJwtMappingRequest {
        id: require_string(fields, "id")?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateJwtMapping {
    pub id: String,
    pub jwt_issuer: String,
    pub jwt_claim_name: String,
    pub jwt_claim_value: String,
    pub token: String,
    pub description: Option<String>,
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JwtMappingChange {
    pub jwt_issuer: Option<String>,
    pub description: Option<Option<String>>,
    pub is_active: Option<Option<bool>>,
    pub token: Option<String>,
    pub updated_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwtMappingRow {
    pub id: String,
    pub jwt_issuer: String,
    pub jwt_claim_name: String,
    pub jwt_claim_value: String,
    pub token: String,
    pub description: Option<String>,
    pub is_active: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JwtMappingResponse {
    pub id: String,
    pub jwt_issuer: Option<String>,
    pub jwt_claim_name: String,
    pub jwt_claim_value: String,
    pub description: Option<String>,
    pub is_active: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
}

impl From<&JwtMappingRow> for JwtMappingResponse {
    fn from(row: &JwtMappingRow) -> Self {
        Self {
            id: row.id.clone(),
            jwt_issuer: Some(row.jwt_issuer.clone()).filter(|issuer| !issuer.is_empty()),
            jwt_claim_name: row.jwt_claim_name.clone(),
            jwt_claim_value: row.jwt_claim_value.clone(),
            description: row.description.clone(),
            is_active: row.is_active,
            created_at: row.created_at,
            updated_at: row.updated_at,
            created_by: row.created_by.clone(),
            updated_by: row.updated_by.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JwtMappingDeleteResponse {
    pub status: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JwtMappingListResponse {
    pub mappings: Vec<JwtMappingResponse>,
    pub total_count: i64,
    pub current_page: i64,
    pub total_pages: i64,
}
