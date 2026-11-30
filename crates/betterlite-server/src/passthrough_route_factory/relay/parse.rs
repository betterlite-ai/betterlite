use axum::http::HeaderMap;
use axum::http::Uri;
use axum::http::header::CONTENT_TYPE;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use url::form_urlencoded;

use crate::guardrails::callback_caps::errors::ProxyException;

use super::super::failure;

// what _parse_request_data_by_content_type returns: query params, custom body and the stream flag
#[derive(Debug, Default)]
pub(super) struct ParsedEnvelope {
    pub(super) query_params: Option<IndexMap<String, String>>,
    pub(super) custom_body: Option<JsonMap>,
    pub(super) stream: Option<bool>,
}

pub(super) fn content_type_of(headers: &HeaderMap) -> String {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn request_query(uri: &Uri) -> IndexMap<String, String> {
    let mut params = IndexMap::new();
    for (name, value) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        params.insert(name.into_owned(), value.into_owned());
    }
    params
}

// final_query_params = parsed dict, updated with the route's query_params
pub(super) fn merged_query(
    parsed: Option<IndexMap<String, String>>,
    route: Option<&IndexMap<String, String>>,
) -> IndexMap<String, String> {
    let mut params = parsed.unwrap_or_default();
    if let Some(extra) = route {
        for (name, value) in extra {
            params.insert(name.clone(), value.clone());
        }
    }
    params
}

pub(super) fn parsed_envelope(
    content_type: &str,
    bytes: &[u8],
    query: &IndexMap<String, String>,
) -> Result<ParsedEnvelope, ProxyException> {
    if content_type.contains("application/json") {
        return json_envelope(bytes, false);
    }
    if content_type.contains("multipart/form-data") {
        return json_envelope(bytes, true);
    }
    if content_type.contains("application/x-www-form-urlencoded") {
        return Ok(ParsedEnvelope::default());
    }
    if query.is_empty() {
        return Ok(ParsedEnvelope::default());
    }
    Ok(ParsedEnvelope {
        query_params: Some(query.clone()),
        custom_body: None,
        stream: None,
    })
}

// await request.json() under both the JSON and the multipart content type; a body that is not JSON is left alone
fn json_envelope(bytes: &[u8], multipart: bool) -> Result<ParsedEnvelope, ProxyException> {
    let Ok(parsed) = serde_json::from_slice::<JsonValue>(bytes) else {
        return Ok(ParsedEnvelope::default());
    };
    let JsonValue::Object(body) = parsed else {
        if multipart {
            return Ok(ParsedEnvelope::default());
        }
        return Err(failure::bad_request(
            "the request body must be a JSON object".to_owned(),
        ));
    };
    let query_params = typed_query_params(body.get("query_params"))?;
    let mut custom_body = typed_custom_body(body.get("custom_body"))?;
    if multipart && custom_body.is_none() && !body.is_empty() {
        custom_body = Some(body.clone());
    }
    let stream = typed_stream(body.get("stream"))?;
    Ok(ParsedEnvelope {
        query_params,
        custom_body,
        stream,
    })
}

fn typed_query_params(
    value: Option<&JsonValue>,
) -> Result<Option<IndexMap<String, String>>, ProxyException> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Object(fields)) => {
            let mut params = IndexMap::new();
            for (name, raw) in fields {
                let JsonValue::String(text) = raw else {
                    return Err(failure::bad_request(format!(
                        "query_params.{name} must be a string"
                    )));
                };
                params.insert(name.clone(), text.clone());
            }
            Ok(Some(params))
        }
        Some(_other) => Err(failure::bad_request(
            "query_params must be an object".to_owned(),
        )),
    }
}

fn typed_custom_body(value: Option<&JsonValue>) -> Result<Option<JsonMap>, ProxyException> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Object(fields)) => Ok(Some(fields.clone())),
        Some(_other) => Err(failure::bad_request(
            "custom_body must be an object".to_owned(),
        )),
    }
}

fn typed_stream(value: Option<&JsonValue>) -> Result<Option<bool>, ProxyException> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Bool(flag)) => Ok(Some(*flag)),
        Some(_other) => Err(failure::bad_request("stream must be a boolean".to_owned())),
    }
}
