use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use thiserror::Error;

const USER_ID: &str = "user_id";

// AnthropicMetadata: the one field Anthropic accepts, with every other key ignored as pydantic ignores it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnthropicMetadata {
    pub user_id: Option<String>,
}

impl AnthropicMetadata {
    // model_dump(exclude_none=True): only the fields the caller actually set
    #[must_use]
    pub fn to_json(&self) -> Json {
        let mut fields = IndexMap::new();
        if let Some(user_id) = &self.user_id {
            fields.insert(USER_ID.to_owned(), Json::Text(user_id.clone()));
        }
        Json::Object(fields)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MetadataError {
    #[error("the field metadata must be an object")]
    NotAnObject,
    #[error("the field metadata.{field} must be {expected}")]
    Field {
        field: &'static str,
        expected: &'static str,
    },
}

// validate_anthropic_api_metadata: a wrong typed user_id is an error that names the field
pub fn validate(metadata: Option<&Json>) -> Result<Option<AnthropicMetadata>, MetadataError> {
    match metadata {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(fields)) => validate_fields(fields).map(Some),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(MetadataError::NotAnObject)
        }
    }
}

fn validate_fields(fields: &IndexMap<String, Json>) -> Result<AnthropicMetadata, MetadataError> {
    let user_id = match fields.get(USER_ID) {
        None | Some(Json::Null) => None,
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(MetadataError::Field {
                field: USER_ID,
                expected: "a string",
            });
        }
    };
    Ok(AnthropicMetadata { user_id })
}
