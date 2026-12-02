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
    let mut map: RequestMap = args
        .extra
        .into_iter()
        .map(|(name, value)| (name, json_of(value)))
        .collect();
    map.insert(String::from(METHOD), Json::Text(args.method));
    map.insert(String::from(ENDPOINT), Json::Text(args.endpoint));
    map.insert(String::from(MODEL), Json::Text(args.model));
    insert_optional_text(&mut map, CUSTOM_LLM_PROVIDER, args.custom_llm_provider);
    insert_optional_text(&mut map, API_BASE, args.api_base);
    insert_optional_text(
        &mut map,
        API_KEY,
        args.api_key.map(|key| key.expose_secret().to_owned()),
    );
    insert_query_params(&mut map, args.request_query_params);
    insert_pairs(&mut map, REQUEST_HEADERS, args.request_headers);
    insert_content(&mut map, args.content);
    insert_data(&mut map, args.data);
    insert_files(&mut map, args.files);
    insert_json(&mut map, args.json);
    insert_pairs(&mut map, PARAMS, args.params);
    insert_pairs(&mut map, COOKIES, args.cookies);
    insert_client(&mut map, args.client)?;
    Ok(GenericRequest {
        call_type: String::from(ALLM_PASSTHROUGH_ROUTE),
        args: map,
    })
}

fn insert_optional_text(map: &mut RequestMap, key: &'static str, value: Option<String>) {
    if let Some(text) = value {
        map.insert(String::from(key), Json::Text(text));
    }
}

fn insert_query_params(map: &mut RequestMap, params: Option<IndexMap<String, String>>) {
    let Some(params) = params else {
        return;
    };
    let fields = params
        .into_iter()
        .map(|(name, value)| (name, Json::Text(value)))
        .collect();
    map.insert(String::from(REQUEST_QUERY_PARAMS), Json::Object(fields));
}

fn insert_pairs(map: &mut RequestMap, key: &'static str, pairs: Option<Vec<(String, String)>>) {
    let Some(pairs) = pairs else {
        return;
    };
    let entries = pairs
        .into_iter()
        .map(|(name, value)| Json::List(vec![Json::Text(name), Json::Text(value)]))
        .collect();
    map.insert(String::from(key), Json::List(entries));
}

fn insert_content(map: &mut RequestMap, content: Option<Bytes>) {
    let Some(content) = content else {
        return;
    };
    let fields = IndexMap::from([(
        String::from(DATA_BASE64),
        Json::Text(STANDARD.encode(content)),
    )]);
    map.insert(String::from(CONTENT), Json::Object(fields));
}

fn insert_data(map: &mut RequestMap, data: Option<Object>) {
    let Some(data) = data else {
        return;
    };
    let fields = data
        .into_iter()
        .map(|(name, value)| (name, json_of(value)))
        .collect();
    map.insert(String::from(DATA), Json::Object(fields));
}

fn insert_files(map: &mut RequestMap, files: Option<Vec<PassthroughUpload>>) {
    let Some(files) = files else {
        return;
    };
    let entries = files.into_iter().map(upload_json).collect();
    map.insert(String::from(FILES), Json::List(entries));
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

fn insert_json(map: &mut RequestMap, json: Option<JsonValue>) {
    if let Some(value) = json {
        map.insert(String::from(JSON), json_of(value));
    }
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
