use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::{
    PassthroughCallArgs, PassthroughCallError, PassthroughClient, PassthroughUpload,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use bytes::Bytes;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use super::keys::{
    API_BASE, API_KEY, CLIENT, CONNECT_TIMEOUT_SECONDS, CONTENT, CONTENT_TYPE, COOKIES, DATA,
    DATA_BASE64, FIELD, FILENAME, FILES, JSON, METHOD, PARAMS, REQUEST_HEADERS,
    REQUEST_QUERY_PARAMS, TIMEOUT_SECONDS,
};
use super::{ALLM_PASSTHROUGH_ROUTE, INTERNAL_STATUS};
use crate::call_setup::RequestMap;
use crate::router_call_contract::GenericRequest;
use crate::router_generic::{CUSTOM_LLM_PROVIDER, ENDPOINT, MODEL};

// The passthrough branch's keyword arguments, with the deployment's own params under them
pub(super) fn passthrough_request(
    args: PassthroughCallArgs,
) -> Result<GenericRequest, PassthroughCallError> {
    let mut map = extra_map(args.extra);
    map.insert(String::from(METHOD), Json::Text(args.method));
    map.insert(String::from(ENDPOINT), Json::Text(args.endpoint));
    map.insert(String::from(MODEL), Json::Text(args.model));
    insert_field(
        &mut map,
        CUSTOM_LLM_PROVIDER,
        args.custom_llm_provider,
        Json::Text,
    );
    insert_field(&mut map, API_BASE, args.api_base, Json::Text);
    insert_field(
        &mut map,
        API_KEY,
        args.api_key.map(|key| key.expose_secret().to_owned()),
        Json::Text,
    );
    insert_field(
        &mut map,
        REQUEST_QUERY_PARAMS,
        args.request_query_params,
        query_params_json,
    );
    insert_field(&mut map, REQUEST_HEADERS, args.request_headers, pairs_json);
    insert_field(&mut map, CONTENT, args.content, content_json);
    insert_field(&mut map, DATA, args.data, data_json);
    insert_field(&mut map, FILES, args.files, files_json);
    insert_field(&mut map, JSON, args.json, json_of);
    insert_field(&mut map, PARAMS, args.params, pairs_json);
    insert_field(&mut map, COOKIES, args.cookies, pairs_json);
    insert_client(&mut map, args.client)?;
    Ok(GenericRequest {
        call_type: String::from(ALLM_PASSTHROUGH_ROUTE),
        args: map,
    })
}

// The deployment's own params, converted from the passthrough field's JSON values
fn extra_map(extra: Object) -> RequestMap {
    extra
        .into_iter()
        .map(|(name, value)| (name, json_of(value)))
        .collect()
}

// A named argument's wire value, left out of the map when absent
fn insert_field<T>(
    map: &mut RequestMap,
    key: &'static str,
    value: Option<T>,
    encode: fn(T) -> Json,
) {
    if let Some(value) = value {
        map.insert(String::from(key), encode(value));
    }
}

fn query_params_json(params: IndexMap<String, String>) -> Json {
    Json::Object(
        params
            .into_iter()
            .map(|(name, value)| (name, Json::Text(value)))
            .collect(),
    )
}

fn pairs_json(pairs: Vec<(String, String)>) -> Json {
    Json::List(
        pairs
            .into_iter()
            .map(|(name, value)| Json::List(vec![Json::Text(name), Json::Text(value)]))
            .collect(),
    )
}

fn content_json(content: Bytes) -> Json {
    Json::Object(IndexMap::from([(
        String::from(DATA_BASE64),
        Json::Text(STANDARD.encode(content)),
    )]))
}

fn data_json(data: Object) -> Json {
    Json::Object(
        data.into_iter()
            .map(|(name, value)| (name, json_of(value)))
            .collect(),
    )
}

fn files_json(files: Vec<PassthroughUpload>) -> Json {
    Json::List(files.into_iter().map(upload_json).collect())
}

fn upload_json(upload: PassthroughUpload) -> Json {
    let mut fields = IndexMap::from([
        (String::from(FIELD), Json::Text(upload.field)),
        (String::from(FILENAME), Json::Text(upload.filename)),
    ]);
    if let Some(content_type) = upload.content_type {
        fields.insert(String::from(CONTENT_TYPE), Json::Text(content_type));
    }
    fields.insert(
        String::from(DATA_BASE64),
        Json::Text(STANDARD.encode(upload.bytes)),
    );
    Json::Object(fields)
}

fn insert_client(
    map: &mut RequestMap,
    client: Option<PassthroughClient>,
) -> Result<(), PassthroughCallError> {
    let Some(client) = client else {
        return Ok(());
    };
    let fields = IndexMap::from([
        (String::from(TIMEOUT_SECONDS), seconds_json(client.timeout)?),
        (
            String::from(CONNECT_TIMEOUT_SECONDS),
            seconds_json(client.connect_timeout)?,
        ),
    ]);
    map.insert(String::from(CLIENT), Json::Object(fields));
    Ok(())
}

fn seconds_json(duration: Duration) -> Result<Json, PassthroughCallError> {
    let Some(number) = Number::from_f64(duration.as_secs_f64()) else {
        return Err(PassthroughCallError::Routing {
            status: INTERNAL_STATUS,
            message: String::from("a client timeout is not a finite number of seconds"),
        });
    };
    Ok(Json::Number(number))
}

fn json_of(value: JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(flag),
        JsonValue::Number(number) => Json::Number(number),
        JsonValue::String(text) => Json::Text(text),
        JsonValue::Array(items) => Json::List(items.into_iter().map(json_of).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .into_iter()
                .map(|(name, value)| (name, json_of(value)))
                .collect(),
        ),
    }
}
