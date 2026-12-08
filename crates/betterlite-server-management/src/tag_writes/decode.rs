use betterlite_config::sections::settings::JsonValue;

use crate::proxy_request_contracts::{ContractError, decode, require_object, supplied_fields};
use crate::tag_writes::records::{TAG_FIELDS, TagDeleteRequest, TagInfoRequest, TagRequest};

// FastAPI reads a body that is not JSON as json_invalid and a field it cannot validate as a model error.
#[derive(Debug, thiserror::Error)]
pub enum TagDecodeError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Contract(#[from] ContractError),
}

pub fn decode_tag_request(bytes: &[u8]) -> Result<TagRequest, TagDecodeError> {
    match serde_json::from_slice(bytes) {
        Ok(value) => tag_request_from_value(&value).map_err(TagDecodeError::from),
        Err(error) => Err(TagDecodeError::Json(error)),
    }
}

pub fn tag_request_from_value(value: &JsonValue) -> Result<TagRequest, ContractError> {
    let fields = require_object(value)?;
    let mut request: TagRequest = decode(&fields)?;
    request.supplied = supplied_fields(&fields, &TAG_FIELDS);
    Ok(request)
}

pub fn tag_delete_from_value(value: &JsonValue) -> Result<TagDeleteRequest, ContractError> {
    let fields = require_object(value)?;
    let request: TagDeleteRequest = decode(&fields)?;
    Ok(request)
}

pub fn tag_info_from_value(value: &JsonValue) -> Result<TagInfoRequest, ContractError> {
    let fields = require_object(value)?;
    let request: TagInfoRequest = decode(&fields)?;
    Ok(request)
}
