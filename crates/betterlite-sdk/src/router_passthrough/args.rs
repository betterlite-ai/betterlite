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
use serde::Deserialize;
use serde::de::DeserializeOwned;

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentWire {
    data_base64: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadWire {
    field: String,
    filename: String,
    content_type: Option<String>,
    data_base64: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientWire {
    timeout_seconds: f64,
    connect_timeout_seconds: f64,
}

pub(super) fn argument_error(key: &str, expected: &'static str) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Argument {
            key: key.to_owned(),
            expected,
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }))
}

pub(super) fn read_args(mut map: RequestMap) -> Result<PassthroughCallArgs, GenericError> {
    Ok(PassthroughCallArgs {
        method: text_at(map.shift_remove(METHOD).as_ref(), METHOD)?,
        endpoint: text_at(map.shift_remove(ENDPOINT).as_ref(), ENDPOINT)?,
        model: text_at(map.shift_remove(MODEL).as_ref(), MODEL)?,
        custom_llm_provider: optional_text_at(
            map.shift_remove(CUSTOM_LLM_PROVIDER).as_ref(),
            CUSTOM_LLM_PROVIDER,
        )?,
        api_base: optional_text_at(map.shift_remove(API_BASE).as_ref(), API_BASE)?,
        api_key: optional_text_at(map.shift_remove(API_KEY).as_ref(), API_KEY)?
            .map(SecretString::from),
        request_query_params: take_wire::<IndexMap<String, String>>(
            &mut map,
            REQUEST_QUERY_PARAMS,
            "an object of strings",
        )?,
        request_headers: take_wire::<Vec<(String, String)>>(&mut map, REQUEST_HEADERS, PAIRS)?,
        content: take_content(&mut map)?,
        data: take_wire::<Object>(&mut map, DATA, "an object")?,
        files: take_files(&mut map)?,
        json: take_value(&mut map, JSON).map(|value| value_of(&value)),
        params: take_wire::<Vec<(String, String)>>(&mut map, PARAMS, PAIRS)?,
        cookies: take_wire::<Vec<(String, String)>>(&mut map, COOKIES, PAIRS)?,
        client: take_client(&mut map)?,
        extra: take_extra(map),
    })
}

pub(super) fn text_at(value: Option<&Json>, key: &'static str) -> Result<String, GenericError> {
    let Some(Json::Text(text)) = value else {
        return Err(argument_error(key, TEXT));
    };
    Ok(text.clone())
}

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

// Absent and null both leave the key unset, as docs/compatibility.md says
fn take_value(map: &mut RequestMap, key: &'static str) -> Option<Json> {
    match map.shift_remove(key) {
        None | Some(Json::Null) => None,
        Some(value) => Some(value),
    }
}

fn take_wire<T>(
    map: &mut RequestMap,
    key: &'static str,
    expected: &'static str,
) -> Result<Option<T>, GenericError>
where
    T: DeserializeOwned,
{
    let Some(value) = take_value(map, key) else {
        return Ok(None);
    };
    serde_json::from_value(value_of(&value))
        .map(Some)
        .map_err(|_error| argument_error(key, expected))
}

// serde's unknown-field error cannot name the field, so this check reports it as the argument's key
fn reject_unknown(value: &Json, allowed: &[&str]) -> Result<(), GenericError> {
    let Json::Object(fields) = value else {
        return Ok(());
    };
    for name in fields.keys() {
        if !allowed.contains(&name.as_str()) {
            return Err(argument_error(name, "a field this call accepts"));
        }
    }
    Ok(())
}

fn take_content(map: &mut RequestMap) -> Result<Option<Bytes>, GenericError> {
    let Some(value) = take_value(map, CONTENT) else {
        return Ok(None);
    };
    reject_unknown(&value, &[DATA_BASE64])?;
    let wire: ContentWire = serde_json::from_value(value_of(&value))
        .map_err(|_error| argument_error(CONTENT, "an object carrying data_base64"))?;
    Ok(Some(Bytes::from(decode_base64(
        DATA_BASE64,
        &wire.data_base64,
    )?)))
}

fn take_files(map: &mut RequestMap) -> Result<Option<Vec<PassthroughUpload>>, GenericError> {
    let Some(value) = take_value(map, FILES) else {
        return Ok(None);
    };
    uploads_of(&value).map(Some)
}

fn uploads_of(value: &Json) -> Result<Vec<PassthroughUpload>, GenericError> {
    let Json::List(items) = value else {
        return Err(argument_error(FILES, "a list of upload objects"));
    };
    for item in items {
        reject_unknown(item, &[FIELD, FILENAME, CONTENT_TYPE, DATA_BASE64])?;
    }
    let wires: Vec<UploadWire> = serde_json::from_value(value_of(value))
        .map_err(|_error| argument_error(FILES, "a list of upload objects"))?;
    wires
        .into_iter()
        .map(upload_of)
        .collect::<Result<Vec<_>, GenericError>>()
}

fn take_client(map: &mut RequestMap) -> Result<Option<PassthroughClient>, GenericError> {
    let Some(value) = take_value(map, CLIENT) else {
        return Ok(None);
    };
    reject_unknown(&value, &[TIMEOUT_SECONDS, CONNECT_TIMEOUT_SECONDS])?;
    let wire: ClientWire = serde_json::from_value(value_of(&value))
        .map_err(|_error| argument_error(CLIENT, "an object of timeouts"))?;
    let timeout = Duration::try_from_secs_f64(wire.timeout_seconds)
        .map_err(|_error| argument_error(TIMEOUT_SECONDS, SECONDS))?;
    let connect_timeout = Duration::try_from_secs_f64(wire.connect_timeout_seconds)
        .map_err(|_error| argument_error(CONNECT_TIMEOUT_SECONDS, SECONDS))?;
    Ok(Some(PassthroughClient {
        timeout,
        connect_timeout,
    }))
}

fn upload_of(wire: UploadWire) -> Result<PassthroughUpload, GenericError> {
    let bytes = Bytes::from(decode_base64(DATA_BASE64, &wire.data_base64)?);
    Ok(PassthroughUpload {
        field: wire.field,
        filename: wire.filename,
        content_type: wire.content_type,
        bytes,
    })
}

fn decode_base64(key: &'static str, text: &str) -> Result<Vec<u8>, GenericError> {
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
