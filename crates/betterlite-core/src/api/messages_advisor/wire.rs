use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};

use super::super::messages_native_execute::error::MessagesExecuteError;
use super::super::messages_native_transform::error::TransformError;

// A modeled wire field: the typed value, or the value that failed the type.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Wire<T> {
    Value(T),
    Other(IgnoredAny),
}

// Read a field through its serde record, so the code names the shape it models.
pub(crate) fn project<T: DeserializeOwned>(value: &Json) -> Result<T, MessagesExecuteError> {
    let encoded = serde_json::to_string(value).map_err(TransformError::from)?;
    serde_json::from_str(&encoded)
        .map_err(TransformError::from)
        .map_err(MessagesExecuteError::from)
}

// A tool can carry a caller's api_key, so its projection buffer is a secret too.
pub(crate) fn project_tool<T: DeserializeOwned>(value: &Json) -> Result<T, MessagesExecuteError> {
    let encoded = SecretString::from(serde_json::to_string(value).map_err(TransformError::from)?);
    serde_json::from_str(encoded.expose_secret())
        .map_err(TransformError::from)
        .map_err(MessagesExecuteError::from)
}

// Write a typed record back as the contract JSON the messages handler carries.
pub(crate) fn to_contract<T: Serialize>(value: &T) -> Result<Json, MessagesExecuteError> {
    let encoded = serde_json::to_string(value).map_err(TransformError::from)?;
    serde_json::from_str(&encoded)
        .map_err(TransformError::from)
        .map_err(MessagesExecuteError::from)
}

// A modeled field's typed value, or the value that arrived in another shape.
pub(crate) fn owned<T: Clone>(
    value: Option<&Wire<T>>,
    field: &'static str,
    expected: &'static str,
) -> Result<Option<T>, MessagesExecuteError> {
    match value {
        None => Ok(None),
        Some(Wire::Value(typed)) => Ok(Some(typed.clone())),
        Some(Wire::Other(_)) => Err(MessagesExecuteError::FieldType { field, expected }),
    }
}

pub(crate) fn forwarded(kwargs: &IndexMap<String, Json>) -> IndexMap<String, Json> {
    let mut forwarded = kwargs.clone();
    let _removed = forwarded.shift_remove("litellm_call_id");
    forwarded
}

// dict(kwargs.pop("metadata", None) or {})
pub(crate) fn metadata_base(
    metadata: Option<&Json>,
) -> Result<IndexMap<String, Json>, MessagesExecuteError> {
    match metadata {
        None | Some(Json::Null) => Ok(IndexMap::new()),
        Some(Json::Object(fields)) => Ok(fields.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(MessagesExecuteError::FieldType {
                field: "metadata",
                expected: "an object",
            })
        }
    }
}

pub(crate) fn sub_call_metadata(
    base: &IndexMap<String, Json>,
    advisor_sub_call: bool,
    parent_request_id: &str,
) -> Json {
    let mut fields = base.clone();
    fields.insert("advisor_sub_call".to_owned(), Json::Bool(advisor_sub_call));
    fields.insert(
        "parent_request_id".to_owned(),
        Json::Text(parent_request_id.to_owned()),
    );
    Json::Object(fields)
}

pub(crate) fn max_uses_message(max_uses: i64) -> String {
    format!(
        "Advisor orchestration loop exceeded max_uses={max_uses}. Increase max_uses in the \
         advisor tool definition or cap the request."
    )
}
