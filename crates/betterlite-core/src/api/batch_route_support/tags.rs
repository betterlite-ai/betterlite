use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use thiserror::Error;

use crate::api::api_boundaries::{ApiBoundariesInput, ApiLimitError, ApiLimits, ItemsBoundary};

const METADATA_KEY: &str = "litellm_metadata";
const TAGS_KEY: &str = "tags";
const KEY_AUTH_METADATA_KEY: &str = "user_api_key_auth_metadata";

#[derive(Debug, Error)]
pub enum MetadataError {
    #[error("the request's `litellm_metadata` must be an object")]
    NotObject,
    #[error(transparent)]
    Limits(#[from] ApiLimitError),
}

// _request_tags: absent or null metadata names no tags; any other non-object is a refused request
pub fn request_tags(
    data: &JsonObject,
    limits: &ApiLimits,
) -> Result<Option<Vec<String>>, MetadataError> {
    match data.get(METADATA_KEY) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(metadata)) => Ok(tags_from_metadata(metadata, limits)?),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(MetadataError::NotObject)
        }
    }
}

// request_tags_from_metadata: the request's own tags when it sent any, otherwise the key's tags
fn tags_from_metadata(
    metadata: &JsonObject,
    limits: &ApiLimits,
) -> Result<Option<Vec<String>>, ApiLimitError> {
    let tags = sanitized_str_tuple(metadata.get(TAGS_KEY), limits)?;
    if tags.as_ref().is_some_and(|list| !list.is_empty()) {
        return Ok(tags);
    }
    match metadata.get(KEY_AUTH_METADATA_KEY) {
        Some(Json::Object(key_metadata)) => sanitized_str_tuple(key_metadata.get(TAGS_KEY), limits),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Null)
        | None => Ok(None),
    }
}

// _sanitized_str_tuple: a list keeps its text entries, NUL bytes stripped, in order; anything else names no tags
fn sanitized_str_tuple(
    value: Option<&Json>,
    limits: &ApiLimits,
) -> Result<Option<Vec<String>>, ApiLimitError> {
    match value {
        Some(Json::List(items)) => {
            limits.check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: items.len(),
            }))?;
            Ok(Some(
                items
                    .iter()
                    .filter_map(|item| match item {
                        Json::Text(text) => Some(text.replace('\0', "")),
                        Json::Bool(_)
                        | Json::Number(_)
                        | Json::List(_)
                        | Json::Object(_)
                        | Json::Null => None,
                    })
                    .collect(),
            ))
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) | Json::Null)
        | None => Ok(None),
    }
}

// _litellm_metadata_of: an object is kept; absent or null gets a fresh mapping on the request; any other value is refused
pub fn litellm_metadata_of(data: &mut JsonObject) -> Result<&mut JsonObject, MetadataError> {
    let needs_creation = match data.get(METADATA_KEY) {
        Some(Json::Object(_)) => false,
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(MetadataError::NotObject);
        }
        Some(Json::Null) | None => true,
    };
    if needs_creation {
        data.insert(METADATA_KEY.to_owned(), Json::Object(JsonObject::new()));
    }
    match data.get_mut(METADATA_KEY) {
        Some(Json::Object(metadata)) => Ok(metadata),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Null)
        | None => Err(MetadataError::NotObject),
    }
}
