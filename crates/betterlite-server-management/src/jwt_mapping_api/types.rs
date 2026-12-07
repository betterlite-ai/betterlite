use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestError {
    pub kind: &'static str,
    pub loc: Vec<String>,
    pub message: String,
}

fn type_error(name: &'static str, kind: &'static str, message: &'static str) -> RequestError {
    RequestError {
        kind,
        loc: vec!["body".to_owned(), name.to_owned()],
        message: message.to_owned(),
    }
}

fn missing_or_type(value: Option<&JsonData>, name: &'static str) -> RequestError {
    match value {
        None => RequestError {
            kind: "missing",
            loc: vec!["body".to_owned(), name.to_owned()],
            message: "Field required".to_owned(),
        },
        Some(_) => type_error(name, "string_type", "Input should be a valid string"),
    }
}

fn required_string(value: Option<&JsonData>, name: &'static str) -> Result<String, RequestError> {
    match value {
        Some(JsonData::String(text)) => Ok(text.clone()),
        other => Err(missing_or_type(other, name)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Nullable<T> {
    Null,
    Value(T),
}

impl<T> Nullable<T>
where
    T: Clone,
{
    pub(crate) fn to_option(&self) -> Option<T> {
        match self {
            Self::Null => None,
            Self::Value(value) => Some(value.clone()),
        }
    }
}

fn nullable_string(
    fields: &BTreeMap<String, JsonData>,
    name: &'static str,
) -> Result<Option<Nullable<String>>, RequestError> {
    match fields.get(name) {
        None => Ok(None),
        Some(JsonData::Null) => Ok(Some(Nullable::Null)),
        Some(_) => Ok(Some(Nullable::Value(required_string(
            fields.get(name),
            name,
        )?))),
    }
}

fn nullable_bool(
    fields: &BTreeMap<String, JsonData>,
    name: &'static str,
) -> Result<Option<Nullable<bool>>, RequestError> {
    let Some(value) = fields.get(name) else {
        return Ok(None);
    };
    if let JsonData::Bool(flag) = value {
        return Ok(Some(Nullable::Value(*flag)));
    }
    if matches!(value, JsonData::Null) {
        return Ok(Some(Nullable::Null));
    }
    Err(type_error(
        name,
        "bool_type",
        "Input should be a valid boolean",
    ))
}

#[derive(Debug, Clone)]
pub struct CreateJwtMappingRequest {
    pub jwt_claim_name: String,
    pub jwt_claim_value: String,
    pub key: Option<SecretString>,
    pub token: Option<String>,
    pub jwt_issuer: Option<String>,
    pub description: Option<String>,
}

pub fn create_request(
    fields: &BTreeMap<String, JsonData>,
) -> Result<CreateJwtMappingRequest, RequestError> {
    Ok(CreateJwtMappingRequest {
        jwt_claim_name: required_string(fields.get("jwt_claim_name"), "jwt_claim_name")?,
        jwt_claim_value: required_string(fields.get("jwt_claim_value"), "jwt_claim_value")?,
        key: nullable_string(fields, "key")?
            .as_ref()
            .and_then(Nullable::to_option)
            .map(SecretString::from),
        token: nullable_string(fields, "token")?
            .as_ref()
            .and_then(Nullable::to_option),
        jwt_issuer: nullable_string(fields, "jwt_issuer")?
            .as_ref()
            .and_then(Nullable::to_option),
        description: nullable_string(fields, "description")?
            .as_ref()
            .and_then(Nullable::to_option),
    })
}

#[derive(Debug, Clone)]
pub struct UpdateJwtMappingRequest {
    pub id: String,
    pub key: Option<SecretString>,
    pub token: Option<String>,
    pub jwt_issuer: Option<Nullable<String>>,
    pub description: Option<Nullable<String>>,
    pub is_active: Option<Nullable<bool>>,
}

pub fn update_request(
    fields: &BTreeMap<String, JsonData>,
) -> Result<UpdateJwtMappingRequest, RequestError> {
    let id = required_string(fields.get("id"), "id")?;
    let key = nullable_string(fields, "key")?
        .as_ref()
        .and_then(Nullable::to_option)
        .map(SecretString::from);
    let token = nullable_string(fields, "token")?
        .as_ref()
        .and_then(Nullable::to_option);
    let jwt_issuer = nullable_string(fields, "jwt_issuer")?;
    let description = nullable_string(fields, "description")?;
    let is_active = nullable_bool(fields, "is_active")?;
    Ok(UpdateJwtMappingRequest {
        id,
        key,
        token,
        jwt_issuer,
        description,
        is_active,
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
        id: required_string(fields.get("id"), "id")?,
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
