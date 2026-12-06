use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::callback_config::CallbackVars;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::member_request_contracts::callbacks::{AddTeamCallback, CallbackSecrets, CallbackType};

pub(crate) const LOGGING_KEY: &str = "logging";
const CALLBACK_NAME_KEY: &str = "callback_name";
const CALLBACK_TYPE_KEY: &str = "callback_type";
const CALLBACK_VARS_KEY: &str = "callback_vars";

// LiteLLM's `team_metadata = _existing_team.metadata`; a NULL column is treated as the empty object prisma defaults to
pub(crate) fn team_metadata(row: &LiteLLMTeamTable) -> Result<Json, serde_json::Error> {
    let Some(metadata) = row.fields.base.metadata.as_ref() else {
        return Ok(Json::Object(IndexMap::new()));
    };
    let text = serde_json::to_string(metadata)?;
    Ok(serde_json::from_str(&text)?)
}

// `team_metadata.get("logging")`, where anything that is not a list counts as absent
pub(crate) fn logging_entries(metadata: &Json) -> Vec<Json> {
    let Json::Object(fields) = metadata else {
        return Vec::new();
    };
    match fields.get(LOGGING_KEY) {
        Some(Json::List(entries)) => entries.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Vec::new(),
    }
}

pub(crate) fn set_logging(metadata: &mut Json, entries: Vec<Json>) {
    let Json::Object(fields) = metadata else {
        return;
    };
    fields.insert(LOGGING_KEY.to_owned(), Json::List(entries));
}

// `data.model_dump()` for the appended entry, with the callback_type default already resolved
pub(crate) fn callback_dump(data: &AddTeamCallback) -> Result<Json, serde_json::Error> {
    let encoded = serde_json::to_value(data)?;
    Ok(serde_json::from_value(encoded)?)
}

pub(crate) fn callback_vars(secrets: &CallbackSecrets) -> Result<CallbackVars, serde_json::Error> {
    let encoded = serde_json::to_value(secrets)?;
    Ok(serde_json::from_value(encoded)?)
}

// [entry.get("callback_vars") or {} for entry in stored_entries], from the decrypted metadata
pub(crate) fn stored_entry_vars(entries: &[Json]) -> Vec<CallbackVars> {
    entries
        .iter()
        .filter_map(|entry| {
            let Json::Object(fields) = entry else {
                return None;
            };
            let vars = match fields.get(CALLBACK_VARS_KEY) {
                Some(Json::Object(vars)) => vars
                    .iter()
                    .filter_map(|(name, value)| match value {
                        Json::Text(text) => Some((name.clone(), text.clone())),
                        Json::Null
                        | Json::Bool(_)
                        | Json::Number(_)
                        | Json::List(_)
                        | Json::Object(_) => None,
                    })
                    .collect(),
                Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
                )
                | None => IndexMap::new(),
            };
            Some(vars)
        })
        .collect()
}

// the exact (callback_name, callback_type) pair, where an omitted type compares equal to a stored null
pub(crate) fn has_pair(entries: &[Json], data: &AddTeamCallback) -> bool {
    let expected = callback_type_json(data.callback_type);
    entries.iter().any(|entry| {
        let Json::Object(fields) = entry else {
            return false;
        };
        let name_matches = matches!(fields.get(CALLBACK_NAME_KEY), Some(Json::Text(name)) if name == &data.callback_name);
        let type_matches = fields.get(CALLBACK_TYPE_KEY).unwrap_or(&Json::Null) == &expected;
        name_matches && type_matches
    })
}

// delete matches every dict entry with the exact callback_name and keeps malformed entries untouched
pub(crate) fn without_callback(entries: &[Json], callback_name: &str) -> Vec<Json> {
    entries
        .iter()
        .filter(|entry| {
            let Json::Object(fields) = entry else {
                return true;
            };
            !matches!(fields.get(CALLBACK_NAME_KEY), Some(Json::Text(name)) if name == callback_name)
        })
        .cloned()
        .collect()
}

// the event text the duplicate message names, where Python's f-string prints None
pub(crate) fn callback_type_text(callback_type: Option<CallbackType>) -> String {
    match callback_type {
        None => "None".to_owned(),
        Some(CallbackType::Success) => "success".to_owned(),
        Some(CallbackType::Failure) => "failure".to_owned(),
        Some(CallbackType::SuccessAndFailure) => "success_and_failure".to_owned(),
    }
}

fn callback_type_json(callback_type: Option<CallbackType>) -> Json {
    match callback_type {
        None => Json::Null,
        Some(CallbackType::Success) => Json::Text("success".to_owned()),
        Some(CallbackType::Failure) => Json::Text("failure".to_owned()),
        Some(CallbackType::SuccessAndFailure) => Json::Text("success_and_failure".to_owned()),
    }
}
