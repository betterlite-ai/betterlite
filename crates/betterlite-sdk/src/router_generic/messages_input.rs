use betterlite_core::api::messages_native_call::records::{
    CallSettings, MessagesNativeCallInput, MessagesNativeRequest,
};
use betterlite_models::decisions::Json;
use secrecy::SecretString;

use super::support::argument_error;
use super::{CUSTOM_LLM_PROVIDER, MESSAGES, MODEL};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::GenericError;

const API_BASE: &str = "api_base";
const API_KEY: &str = "api_key";
const CLIENT: &str = "client";
const CONTAINER: &str = "container";
const MAX_TOKENS: &str = "max_tokens";
const METADATA: &str = "metadata";
const STOP_SEQUENCES: &str = "stop_sequences";
const STREAM: &str = "stream";
const SYSTEM: &str = "system";
const TEMPERATURE: &str = "temperature";
const THINKING: &str = "thinking";
const TOOL_CHOICE: &str = "tool_choice";
const TOOLS: &str = "tools";
const TOP_K: &str = "top_k";
const TOP_P: &str = "top_p";

// The typed request anthropic_messages declares; every other key is a caller extra the handler forwards.
pub(super) fn messages_input(
    mut args: RequestMap,
) -> Result<MessagesNativeCallInput, GenericError> {
    args.shift_remove(CLIENT);
    let request = MessagesNativeRequest {
        model: take_text(&mut args, MODEL)?,
        messages: take_list(&mut args, MESSAGES)?,
        max_tokens: take_integer(&mut args, MAX_TOKENS)?,
        metadata: take_json(&mut args, METADATA),
        stop_sequences: take_strings(&mut args, STOP_SEQUENCES)?,
        stream: take_bool(&mut args, STREAM)?,
        system: take_json(&mut args, SYSTEM),
        temperature: take_float(&mut args, TEMPERATURE)?,
        thinking: take_json(&mut args, THINKING),
        tool_choice: take_json(&mut args, TOOL_CHOICE),
        tools: take_list_option(&mut args, TOOLS)?,
        top_k: take_integer(&mut args, TOP_K)?,
        top_p: take_float(&mut args, TOP_P)?,
        container: take_json(&mut args, CONTAINER),
        api_base: take_option_text(&mut args, API_BASE)?,
        custom_llm_provider: take_option_text(&mut args, CUSTOM_LLM_PROVIDER)?,
        presanitized: false,
        api_key: take_secret(&mut args, API_KEY)?,
        client: None,
    };
    Ok(MessagesNativeCallInput {
        request,
        settings: CallSettings::default(),
        forwarded: args,
    })
}

fn take_text(map: &mut RequestMap, key: &'static str) -> Result<String, GenericError> {
    match map.shift_remove(key) {
        Some(Json::Text(text)) => Ok(text),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(key, "a string"))
        }
    }
}

fn take_option_text(
    map: &mut RequestMap,
    key: &'static str,
) -> Result<Option<String>, GenericError> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text)),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(key, "a string"))
        }
    }
}

fn take_list(map: &mut RequestMap, key: &'static str) -> Result<Vec<Json>, GenericError> {
    match map.shift_remove(key) {
        Some(Json::List(items)) => Ok(items),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Err(argument_error(key, "a list"))
        }
    }
}

fn take_list_option(
    map: &mut RequestMap,
    key: &'static str,
) -> Result<Option<Vec<Json>>, GenericError> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::List(items)) => Ok(Some(items)),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Err(argument_error(key, "a list"))
        }
    }
}

fn take_strings(
    map: &mut RequestMap,
    key: &'static str,
) -> Result<Option<Vec<String>>, GenericError> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::List(items)) => {
            let mut texts = Vec::with_capacity(items.len());
            for item in items {
                let Json::Text(text) = item else {
                    return Err(argument_error(key, "a list of strings"));
                };
                texts.push(text);
            }
            Ok(Some(texts))
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Err(argument_error(key, "a list of strings"))
        }
    }
}

fn take_integer(map: &mut RequestMap, key: &'static str) -> Result<Option<i64>, GenericError> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => match number.as_i64() {
            Some(value) => Ok(Some(value)),
            None => Err(argument_error(key, "an integer")),
        },
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(key, "an integer"))
        }
    }
}

fn take_float(map: &mut RequestMap, key: &'static str) -> Result<Option<f64>, GenericError> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => match number.as_f64() {
            Some(value) => Ok(Some(value)),
            None => Err(argument_error(key, "a number")),
        },
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(key, "a number"))
        }
    }
}

fn take_bool(map: &mut RequestMap, key: &'static str) -> Result<bool, GenericError> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => Ok(false),
        Some(Json::Bool(value)) => Ok(value),
        Some(Json::Text(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(key, "a boolean"))
        }
    }
}

fn take_json(map: &mut RequestMap, key: &'static str) -> Option<Json> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => None,
        Some(value) => Some(value),
    }
}

fn take_secret(
    map: &mut RequestMap,
    key: &'static str,
) -> Result<Option<SecretString>, GenericError> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(value)) => Ok(Some(SecretString::from(value))),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(key, "a string"))
        }
    }
}
