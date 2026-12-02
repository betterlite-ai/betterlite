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
    API_BASE, API_KEY, CLIENT, CONNECT_TIMEOUT_SECONDS, CONTENT, COOKIES, DATA, DATA_BASE64, FILES,
    JSON, METHOD, PARAMS, REQUEST_HEADERS, REQUEST_QUERY_PARAMS, TIMEOUT_SECONDS,
};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_generic::{CUSTOM_LLM_PROVIDER, ENDPOINT, MODEL};

const TEXT: &str = "a string";
const PAIRS: &str = "a list of name and value strings";
const BASE64: &str = "a base64 string";
const SECONDS: &str = "a number of seconds";

// The wire shape of the content argument: the encoded bytes under data_base64
#[derive(Deserialize)]
struct ContentWire {
    data_base64: String,
}

// The wire shape of one uploaded file
#[derive(Deserialize)]
struct UploadWire {
    field: String,
    filename: String,
    content_type: Option<String>,
    data_base64: String,
}

// The wire shape of the client timeouts
#[derive(Deserialize)]
struct ClientWire {
    timeout_seconds: f64,
    connect_timeout_seconds: f64,
}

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
    let request_query_params = take_wire::<IndexMap<String, String>>(
        &mut map,
        REQUEST_QUERY_PARAMS,
        "an object of strings",
    )?;
    let request_headers = take_wire::<Vec<(String, String)>>(&mut map, REQUEST_HEADERS, PAIRS)?;
    let content = take_content(&mut map)?;
    let data = take_wire::<Object>(&mut map, DATA, "an object")?;
    let files = take_files(&mut map)?;
    let json = take_json(&mut map)?;
    let params = take_wire::<Vec<(String, String)>>(&mut map, PARAMS, PAIRS)?;
    let cookies = take_wire::<Vec<(String, String)>>(&mut map, COOKIES, PAIRS)?;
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
    let Some(Json::Text(text)) = value else {
        return Err(argument_error(key, TEXT));
    };
    Ok(text.clone())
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

// A key's value read through its wire type; absent and null both mean unset
fn take_wire<T>(
    map: &mut RequestMap,
    key: &'static str,
    expected: &'static str,
) -> Result<Option<T>, GenericError>
where
    T: DeserializeOwned,
{
    let Some(value) = map.shift_remove(key) else {
        return Ok(None);
    };
    if matches!(value, Json::Null) {
        return Ok(None);
    }
    serde_json::from_value(value_of(&value))
        .map(Some)
        .map_err(|_error| argument_error(key, expected))
}

fn take_content(map: &mut RequestMap) -> Result<Option<Bytes>, GenericError> {
    let wire = take_wire::<ContentWire>(map, CONTENT, "an object carrying data_base64")?;
    wire.map(|wire| decode_base64(DATA_BASE64, &wire.data_base64).map(Bytes::from))
        .transpose()
}

fn take_files(map: &mut RequestMap) -> Result<Option<Vec<PassthroughUpload>>, GenericError> {
    let Some(wires) = take_wire::<Vec<UploadWire>>(map, FILES, "a list of upload objects")? else {
        return Ok(None);
    };
    wires
        .into_iter()
        .map(upload_of)
        .collect::<Result<Vec<_>, GenericError>>()
        .map(Some)
}

fn take_json(map: &mut RequestMap) -> Result<Option<JsonValue>, GenericError> {
    match map.shift_remove(JSON) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => Ok(Some(value_of(&value))),
    }
}

fn take_client(map: &mut RequestMap) -> Result<Option<PassthroughClient>, GenericError> {
    let Some(wire) = take_wire::<ClientWire>(map, CLIENT, "an object of timeouts")? else {
        return Ok(None);
    };
    let timeout = timeout_of(TIMEOUT_SECONDS, wire.timeout_seconds)?;
    let connect_timeout = timeout_of(CONNECT_TIMEOUT_SECONDS, wire.connect_timeout_seconds)?;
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

fn timeout_of(key: &'static str, seconds: f64) -> Result<Duration, GenericError> {
    Duration::try_from_secs_f64(seconds).map_err(|_error| argument_error(key, SECONDS))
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
