use std::collections::BTreeMap;

use super::render;
use crate::messages_call::{CallFailure, MessagesCallError};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryRequest;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::de::DeserializeOwned;

pub(super) fn entry_request(
    data: JsonMap,
    default_max_tokens: i64,
) -> Result<MessagesEntryRequest, MessagesCallError> {
    let mut fields = fields_of(data)?;
    let max_tokens = match fields.shift_remove("max_tokens") {
        None | Some(Json::Null) => default_max_tokens,
        Some(value) => typed(value, "max_tokens")?,
    };
    Ok(MessagesEntryRequest {
        max_tokens,
        messages: optional(&mut fields, "messages")?
            .ok_or_else(|| field_error("messages", "is required"))?,
        model: optional(&mut fields, "model")?
            .ok_or_else(|| field_error("model", "is required"))?,
        metadata: optional(&mut fields, "metadata")?,
        stop_sequences: optional(&mut fields, "stop_sequences")?,
        stream: optional(&mut fields, "stream")?,
        system: optional(&mut fields, "system")?,
        temperature: optional(&mut fields, "temperature")?,
        thinking: optional(&mut fields, "thinking")?,
        tool_choice: optional(&mut fields, "tool_choice")?,
        tools: optional(&mut fields, "tools")?,
        top_k: optional(&mut fields, "top_k")?,
        top_p: optional(&mut fields, "top_p")?,
        api_key: optional::<String>(&mut fields, "api_key")?.map(SecretString::from),
        api_base: optional(&mut fields, "api_base")?,
        client: None,
        custom_llm_provider: optional(&mut fields, "custom_llm_provider")?,
        kwargs: fields,
    })
}
fn fields_of(data: JsonMap) -> Result<IndexMap<String, Json>, MessagesCallError> {
    let mut fields = IndexMap::with_capacity(data.len());
    for (name, value) in data {
        let converted: Json = serde_json::from_value(value)
            .map_err(|error| render::plain(format!("the field {name} is not JSON: {error}")))?;
        fields.insert(name, converted);
    }
    Ok(fields)
}

fn optional<T>(
    fields: &mut IndexMap<String, Json>,
    name: &'static str,
) -> Result<Option<T>, MessagesCallError>
where
    T: DeserializeOwned,
{
    match fields.shift_remove(name) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => typed(value, name).map(Some),
    }
}
fn typed<T>(value: Json, name: &'static str) -> Result<T, MessagesCallError>
where
    T: DeserializeOwned,
{
    let converted =
        serde_json::to_value(value).map_err(|_error| field_error(name, "has the wrong type"))?;
    serde_json::from_value(converted).map_err(|_error| field_error(name, "has the wrong type"))
}
pub(super) fn number<T>(
    value: Option<Json>,
    name: &'static str,
) -> Result<Option<T>, MessagesCallError>
where
    T: DeserializeOwned,
{
    let Some(candidate) = value.filter(|candidate| !matches!(candidate, Json::Null)) else {
        return Ok(None);
    };
    typed(candidate, name).map(Some)
}

fn field_error(name: &'static str, what: &'static str) -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status: Some(400_u16),
        message: format!("the field {name} {what}"),
        error_type: None,
        param: Some(name.to_owned()),
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
        provider_headers: None,
    }))
}
