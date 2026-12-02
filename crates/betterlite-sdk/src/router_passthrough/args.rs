use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::{
    PassthroughCallArgs, PassthroughClient, PassthroughUpload,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use bytes::Bytes;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::keys::{
    API_BASE, API_KEY, CLIENT, CONNECT_TIMEOUT_SECONDS, CONTENT, CONTENT_TYPE, COOKIES, DATA,
    DATA_BASE64, FIELD, FILENAME, FILES, JSON, METHOD, PARAMS, REQUEST_HEADERS,
    REQUEST_QUERY_PARAMS, TIMEOUT_SECONDS,
};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_generic::{CUSTOM_LLM_PROVIDER, ENDPOINT, MODEL};

const TEXT: &str = "a string";
const PAIRS: &str = "a list of name and value strings";
const BASE64: &str = "a base64 string";
const SECONDS: &str = "a number of seconds";

// B10154's Argument failure, naming the key its value sits under
pub(super) fn argument_error(key: &str, expected: &'static str) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Argument {
            key: key.to_owned(),
            expected,
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
    }))
}

// The arguments the router's generic attempt hands the executor, back in B8690's typed form
pub(super) fn read_args(mut map: RequestMap) -> Result<PassthroughCallArgs, GenericError> {
    let method = text_at(map.shift_remove(METHOD).as_ref(), METHOD)?;
    let endpoint = text_at(map.shift_remove(ENDPOINT).as_ref(), ENDPOINT)?;
    let model = text_at(map.shift_remove(MODEL).as_ref(), MODEL)?;
    let custom_llm_provider = optional_text_at(
        map.shift_remove(CUSTOM_LLM_PROVIDER).as_ref(),
        CUSTOM_LLM_PROVIDER,
    )?;
    let api_base = optional_text_at(map.shift_remove(API_BASE).as_ref(), API_BASE)?;
    let api_key =
        optional_text_at(map.shift_remove(API_KEY).as_ref(), API_KEY)?.map(SecretString::from);
    let request_query_params = take_query_params(&mut map)?;
    let request_headers = take_pairs(&mut map, REQUEST_HEADERS)?;
    let content = take_content(&mut map)?;
    let data = take_data(&mut map)?;
    let files = take_files(&mut map)?;
    let json = take_json(&mut map)?;
    let params = take_pairs(&mut map, PARAMS)?;
    let cookies = take_pairs(&mut map, COOKIES)?;
    let client = take_client(&mut map)?;
    let extra = take_extra(map);
    Ok(PassthroughCallArgs {
        method,
        endpoint,
        model,
        custom_llm_provider,
        api_base,
        api_key,
        request_query_params,
        request_headers,
        content,
        data,
        files,
        json,
        params,
        cookies,
        client,
        extra,
    })
}

// A required string the map holds under its key
pub(super) fn text_at(value: Option<&Json>, key: &'static str) -> Result<String, GenericError> {
    match value {
        Some(Json::Text(text)) => Ok(text.clone()),
        None
        | Some(Json::Null)
        | Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(key, TEXT))
        }
    }
}

// An optional string the map holds under its key; absent and null both mean unset
pub(super) fn optional_text_at(
    value: Option<&Json>,
    key: &'static str,
) -> Result<Option<String>, GenericError> {
    match value {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(key, TEXT))
        }
    }
}

fn take_query_params(
    map: &mut RequestMap,
) -> Result<Option<IndexMap<String, String>>, GenericError> {
    match map.shift_remove(REQUEST_QUERY_PARAMS) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(fields)) => {
            let mut params = IndexMap::with_capacity(fields.len());
            for (name, value) in fields {
                let Json::Text(text) = value else {
                    return Err(argument_error(REQUEST_QUERY_PARAMS, "an object of strings"));
                };
                params.insert(name, text);
            }
            Ok(Some(params))
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(argument_error(REQUEST_QUERY_PARAMS, "an object of strings"))
        }
    }
}

fn take_pairs(
    map: &mut RequestMap,
    key: &'static str,
) -> Result<Option<Vec<(String, String)>>, GenericError> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::List(items)) => {
            let mut pairs = Vec::with_capacity(items.len());
            for item in items {
                let Json::List(pair) = item else {
                    return Err(argument_error(key, PAIRS));
                };
                let [Json::Text(name), Json::Text(value)] = pair.as_slice() else {
                    return Err(argument_error(key, PAIRS));
                };
                pairs.push((name.clone(), value.clone()));
            }
            Ok(Some(pairs))
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Err(argument_error(key, PAIRS))
        }
    }
}

fn take_content(map: &mut RequestMap) -> Result<Option<Bytes>, GenericError> {
    match map.shift_remove(CONTENT) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(mut fields)) => {
            let Some(value) = fields.shift_remove(DATA_BASE64) else {
                return Err(argument_error(DATA_BASE64, BASE64));
            };
            Ok(Some(Bytes::from(decode_base64(DATA_BASE64, value)?)))
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(argument_error(CONTENT, "an object carrying data_base64"))
        }
    }
}

fn take_data(map: &mut RequestMap) -> Result<Option<Object>, GenericError> {
    match map.shift_remove(DATA) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(fields)) => Ok(Some(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), value_of(value)))
                .collect(),
        )),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(argument_error(DATA, "an object"))
        }
    }
}

fn take_files(map: &mut RequestMap) -> Result<Option<Vec<PassthroughUpload>>, GenericError> {
    match map.shift_remove(FILES) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::List(items)) => {
            let mut files = Vec::with_capacity(items.len());
            for item in items {
                files.push(upload_of(item)?);
            }
            Ok(Some(files))
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Err(argument_error(FILES, "a list of upload objects"))
        }
    }
}

fn upload_of(item: Json) -> Result<PassthroughUpload, GenericError> {
    let Json::Object(mut fields) = item else {
        return Err(argument_error(FILES, "a list of upload objects"));
    };
    let field = text_at(fields.shift_remove(FIELD).as_ref(), FIELD)?;
    let filename = text_at(fields.shift_remove(FILENAME).as_ref(), FILENAME)?;
    let content_type = optional_text_at(fields.shift_remove(CONTENT_TYPE).as_ref(), CONTENT_TYPE)?;
    let Some(value) = fields.shift_remove(DATA_BASE64) else {
        return Err(argument_error(DATA_BASE64, BASE64));
    };
    let bytes = Bytes::from(decode_base64(DATA_BASE64, value)?);
    Ok(PassthroughUpload {
        field,
        filename,
        content_type,
        bytes,
    })
}

fn take_json(map: &mut RequestMap) -> Result<Option<JsonValue>, GenericError> {
    match map.shift_remove(JSON) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => Ok(Some(value_of(&value))),
    }
}

fn take_client(map: &mut RequestMap) -> Result<Option<PassthroughClient>, GenericError> {
    match map.shift_remove(CLIENT) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(mut fields)) => {
            let timeout = seconds_of(&mut fields, TIMEOUT_SECONDS)?;
            let connect_timeout = seconds_of(&mut fields, CONNECT_TIMEOUT_SECONDS)?;
            Ok(Some(PassthroughClient {
                timeout,
                connect_timeout,
            }))
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(argument_error(CLIENT, "an object of timeouts"))
        }
    }
}

fn seconds_of(
    fields: &mut IndexMap<String, Json>,
    key: &'static str,
) -> Result<Duration, GenericError> {
    let Some(Json::Number(number)) = fields.shift_remove(key) else {
        return Err(argument_error(key, SECONDS));
    };
    let Some(seconds) = number.as_f64() else {
        return Err(argument_error(key, SECONDS));
    };
    Duration::try_from_secs_f64(seconds).map_err(|_error| argument_error(key, SECONDS))
}

fn decode_base64(key: &'static str, value: Json) -> Result<Vec<u8>, GenericError> {
    let Json::Text(text) = value else {
        return Err(argument_error(key, BASE64));
    };
    STANDARD
        .decode(text)
        .map_err(|_error| argument_error(key, BASE64))
}

// Every key the call's named arguments did not take keeps its JSON value for B8690's call
fn take_extra(map: RequestMap) -> Object {
    map.into_iter()
        .map(|(name, value)| (name, value_of(&value)))
        .collect()
}

fn value_of(json: &Json) -> JsonValue {
    match json {
        Json::Null => JsonValue::Null,
        Json::Bool(flag) => JsonValue::Bool(*flag),
        Json::Number(number) => JsonValue::Number(number.clone()),
        Json::Text(text) => JsonValue::String(text.clone()),
        Json::List(items) => JsonValue::Array(items.iter().map(value_of).collect()),
        Json::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), value_of(value)))
                .collect(),
        ),
    }
}
