use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_faults::{DbError, ErrorType};
use bytes::Bytes;
use http::{HeaderMap, Method};

use super::AdmissionRequest;

#[derive(Debug, thiserror::Error)]
pub enum KeyFixtureError {
    #[error(transparent)]
    Fields(#[from] serde_json::Error),
    #[error(transparent)]
    Auth(#[from] AuthError),
}

pub fn key(fields: &str) -> Result<UserAPIKeyAuth, KeyFixtureError> {
    let input: BTreeMap<String, JsonData> = serde_json::from_str(fields)?;
    Ok(UserAPIKeyAuth::construct(AuthInput::Dict(input))?)
}

#[must_use]
pub fn request() -> AdmissionRequest {
    AdmissionRequest {
        route: "/mcp".to_owned(),
        method: Method::POST,
        headers: HeaderMap::new(),
        client_ip: None,
        body: Bytes::new(),
    }
}

#[must_use]
pub fn fault(kind: ErrorType, cause: Option<Box<DbError>>) -> DbError {
    DbError {
        error_type: kind,
        message: "fault".to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause,
    }
}
