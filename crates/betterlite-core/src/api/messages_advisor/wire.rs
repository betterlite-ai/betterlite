use betterlite_anthropic::tools::wire::ADVISOR_TYPE;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::super::messages_native_execute::error::MessagesExecuteError;

// t.get("type"), with a non-string type reading as missing.
pub(crate) fn text<'json>(fields: &'json IndexMap<String, Json>, key: &str) -> Option<&'json str> {
    match fields.get(key) {
        Some(Json::Text(value)) => Some(value.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// tool.get(name) for a string key, with an absent or null one reading as None.
pub(crate) fn text_field(
    fields: &IndexMap<String, Json>,
    name: &'static str,
) -> Result<Option<String>, MessagesExecuteError> {
    match fields.get(name) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(value)) => Ok(Some(value.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(MessagesExecuteError::FieldType {
                field: name,
                expected: "a string",
            })
        }
    }
}

// isinstance(value, dict), for the response and message objects the loop reads.
pub(crate) fn object(value: &Json) -> Option<&IndexMap<String, Json>> {
    match value {
        Json::Object(fields) => Some(fields),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

pub(crate) fn is_advisor_tool(value: &Json) -> bool {
    matches!(
        value,
        Json::Object(fields) if text(fields, "type") == Some(ADVISOR_TYPE)
    )
}

// The caller's extras without the call id the loop consumes.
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
