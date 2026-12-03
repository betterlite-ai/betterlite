use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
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

// Read a value back as the other serde shape, whichever direction the record goes.
pub(crate) fn convert<S, T>(value: &S) -> Result<T, MessagesExecuteError>
where
    S: Serialize,
    T: DeserializeOwned,
{
    let encoded = serde_json::to_string(value).map_err(TransformError::from)?;
    serde_json::from_str(&encoded)
        .map_err(TransformError::from)
        .map_err(MessagesExecuteError::from)
}

// A tool field read through its serde record: its typed value, or the value that failed the type.
pub(crate) fn tool_field<T>(value: Option<&Json>) -> Option<Wire<T>>
where
    T: DeserializeOwned,
{
    let given = value?;
    if matches!(given, Json::Null) {
        return None;
    }
    convert::<Json, Wire<T>>(given).ok()
}

// The api_key is copied straight into its protected type, never into a plain serialization buffer.
pub(crate) fn secret_field(value: Option<&Json>) -> Option<Wire<SecretString>> {
    match value {
        None | Some(Json::Null) => None,
        Some(Json::Text(text)) => Some(Wire::Value(SecretString::from(text.clone()))),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Some(Wire::Other(IgnoredAny))
        }
    }
}

// A modeled field's typed value, or the value that arrived in another shape.
pub(crate) fn owned<T>(
    value: Option<&Wire<T>>,
    field: &'static str,
    expected: &'static str,
) -> Result<Option<T>, MessagesExecuteError>
where
    T: Clone,
{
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
