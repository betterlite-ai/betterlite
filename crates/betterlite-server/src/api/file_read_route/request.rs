use std::collections::BTreeMap;

use axum::Json;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_credentials::hints::ModelHints;
use betterlite_core::api::file_provider_read::{Kwarg, ReadKwargs, ReadProvider};
use betterlite_core::api::fine_tuning_read::{ReadTimeout, ReadTimeoutValue};
use betterlite_models::decisions::Json as TypedJson;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use secrecy::SecretString;
use serde::Serialize;

const INTEGER_PARSING_MESSAGE: &str =
    "Input should be a valid integer, unable to parse string as an integer";

// The query parameters FastAPI declares for the two routes; every repeated name keeps its last value
pub(super) struct Query {
    pub provider: Option<String>,
    pub custom_llm_provider: Option<String>,
    pub target_model_names: Option<String>,
    pub purpose: Option<String>,
    pub limit: Option<i64>,
    pub after: Option<String>,
    pub model: Option<String>,
}

#[derive(Serialize)]
struct Issue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: &'static str,
    input: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<Issue>,
}

pub(super) fn decode(uri: &Uri) -> Result<Query, Response> {
    let values = uri_values(uri);
    let limit = match values.get("limit") {
        None => None,
        Some(text) => match text.trim().parse::<i64>() {
            Ok(limit) => Some(limit),
            Err(_) => return Err(invalid_limit(text)),
        },
    };
    Ok(Query {
        provider: values.get("provider").cloned(),
        custom_llm_provider: values.get("custom_llm_provider").cloned(),
        target_model_names: values.get("target_model_names").cloned(),
        purpose: values.get("purpose").cloned(),
        limit,
        after: values.get("after").cloned(),
        model: values.get("model").cloned(),
    })
}

fn invalid_limit(input: &str) -> Response {
    let body = ValidationBody {
        detail: vec![Issue {
            kind: "int_parsing",
            loc: ["query", "limit"],
            msg: INTEGER_PARSING_MESSAGE,
            input: input.to_owned(),
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

fn uri_values(uri: &Uri) -> BTreeMap<String, String> {
    form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

pub(super) fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

// handle_model_based_routing's second source: the post-pre-call body's model, then the query model, then x-litellm-model
pub(super) fn model_hints(data: &JsonMap, query: &Query, headers: &HeaderMap) -> ModelHints {
    ModelHints {
        body: data
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        query: query.model.clone(),
        header: header_text(headers, "x-litellm-model"),
    }
}

// The server keeps request data as serde_json's map; credential preparation works on the decisions Json model
pub(super) fn typed(data: &JsonMap) -> JsonObject {
    data.iter()
        .filter_map(|(name, value)| {
            let parsed = serde_json::from_value::<TypedJson>(value.clone()).ok()?;
            Some((name.clone(), parsed))
        })
        .collect()
}

pub(super) fn untyped(data: &JsonObject) -> JsonMap {
    data.iter()
        .filter_map(|(name, value)| {
            let parsed = serde_json::to_value(value).ok()?;
            Some((name.clone(), parsed))
        })
        .collect()
}

pub(super) fn read_kwargs(data: &JsonMap, provider: &str) -> ReadKwargs {
    ReadKwargs {
        custom_llm_provider: ReadProvider(provider.to_owned()),
        extra_headers: string_map(data.get("extra_headers")),
        extra_body: string_map(data.get("extra_body")),
        api_base: text(data, "api_base"),
        api_key: text(data, "api_key").map(SecretString::from),
        api_version: text(data, "api_version"),
        organization: text(data, "organization"),
        timeout: read_timeout(data.get("timeout")),
        request_timeout: plain_timeout(data.get("request_timeout")),
        max_retries: data.get("max_retries").and_then(JsonValue::as_i64),
        is_async: false,
        litellm_call_id: kwarg(data.get("litellm_call_id")),
        id: kwarg(data.get("id")),
        after: None,
        limit: None,
        order: None,
    }
}

fn text(data: &JsonMap, key: &str) -> Option<String> {
    data.get(key).and_then(JsonValue::as_str).map(str::to_owned)
}

fn string_map(value: Option<&JsonValue>) -> Option<BTreeMap<String, String>> {
    let fields = match value {
        Some(JsonValue::Object(fields)) => fields,
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | None => return None,
    };
    let entries = fields
        .iter()
        .filter_map(|(name, value)| {
            let text = value.as_str()?;
            Some((name.clone(), text.to_owned()))
        })
        .collect::<BTreeMap<_, _>>();
    (!entries.is_empty()).then_some(entries)
}

fn kwarg(value: Option<&JsonValue>) -> Kwarg {
    match value {
        Some(JsonValue::String(text)) => Kwarg::Text(text.clone()),
        Some(JsonValue::Null) => Kwarg::Null,
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        )
        | None => Kwarg::Absent,
    }
}

fn read_timeout(value: Option<&JsonValue>) -> Option<ReadTimeout> {
    plain_timeout(value).map(ReadTimeout::Plain)
}

fn plain_timeout(value: Option<&JsonValue>) -> Option<ReadTimeoutValue> {
    match value? {
        JsonValue::Number(number) => Some(ReadTimeoutValue::Number(number.clone())),
        JsonValue::String(text) => Some(ReadTimeoutValue::Text(text.clone())),
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Array(_) | JsonValue::Object(_) => None,
    }
}
