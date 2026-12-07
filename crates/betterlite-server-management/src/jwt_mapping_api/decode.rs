use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::private_json::safe_json::safe_json_loads;
use serde::Serialize;

// The owned outside-byte boundary: the logging loader bounds the bytes at 1 MiB and the JSON at depth 64.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error(transparent)]
    Bounded(#[from] PrivateJsonError),
    #[error("the JWT key mapping document is not valid JSON")]
    Document(#[source] serde_json::Error),
    #[error("the JWT key mapping document is not a JSON object")]
    NotAnObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct TypedValue {
    pub json: JsonData,
}

pub fn decode_jwt_mapping_request(bytes: &[u8]) -> Result<TypedValue, DecodeError> {
    let loaded = match safe_json_loads(bytes) {
        Ok(value) => value,
        Err(PrivateJsonError::Decode(document)) => return Err(DecodeError::Document(document)),
        Err(error) => return Err(DecodeError::Bounded(error)),
    };
    let value = serde_json::from_value::<JsonData>(loaded).map_err(DecodeError::Document)?;
    let JsonData::Object(_) = value else {
        return Err(DecodeError::NotAnObject);
    };
    Ok(TypedValue { json: value })
}
