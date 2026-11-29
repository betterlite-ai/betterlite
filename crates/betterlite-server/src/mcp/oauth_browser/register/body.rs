use std::collections::BTreeMap;

use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue as ConfigJson;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{
    JsonObject as BodyObject, RequestBodyError, RequestBodyInput,
};
use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;

use crate::api::request_body::read_request_body;
use crate::mcp::oauth_routes::ports::RequestParts;

pub(super) const MAX_BODY_BYTES: usize = 0x0100_0000;

// LiteLLM tests data.get("redirect_uris") for truthiness, so any non-empty value takes the DCR branch
pub(super) fn redirect_uris_supplied(value: Option<&ConfigJson>) -> bool {
    match value {
        None | Some(ConfigJson::Null) => false,
        Some(ConfigJson::Bool(flag)) => *flag,
        Some(ConfigJson::Number(number)) => number.as_f64().is_none_or(|float| float != 0.0_f64),
        Some(ConfigJson::String(text)) => !text.is_empty(),
        Some(ConfigJson::Array(items)) => !items.is_empty(),
        Some(ConfigJson::Object(entries)) => !entries.is_empty(),
    }
}

pub(super) fn stored_value(value: &ConfigJson) -> StoredJson {
    match value {
        ConfigJson::Null => StoredJson::Null,
        ConfigJson::Bool(flag) => StoredJson::Bool(*flag),
        ConfigJson::Number(number) => StoredJson::Number(number.clone()),
        ConfigJson::String(text) => StoredJson::String(text.clone()),
        ConfigJson::Array(items) => StoredJson::Array(items.iter().map(stored_value).collect()),
        ConfigJson::Object(entries) => StoredJson::Object(
            entries
                .iter()
                .map(|(field, item)| (field.clone(), stored_value(item)))
                .collect(),
        ),
    }
}

// B1100's decoder: the content type picks the branch, and an empty body is {}
pub(super) fn read_json_body(
    request: &RequestParts,
    bytes: &[u8],
) -> Result<BodyObject, RequestBodyError> {
    let headers: BTreeMap<String, String> = request
        .headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_ascii_lowercase(), text.to_owned()))
        })
        .collect();
    let query_params: BTreeMap<String, String> =
        form_urlencoded::parse(request.uri.query().unwrap_or_default().as_bytes())
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
    let input = RequestBodyInput {
        method: request.method.clone(),
        route_path: request.uri.path().to_owned(),
        headers,
        query_params,
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    };
    let result = read_request_body(
        &input,
        &RequestBodySettings::default(),
        &ApiLimits::default(),
    )?;
    Ok(result.body)
}
