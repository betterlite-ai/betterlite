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

pub(super) struct Query {
    pub provider: Option<String>,
    pub target_model_names: Option<String>,
    pub purpose: Option<String>,
    pub limit: Option<i64>,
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

pub(super) fn decode(uri: &Uri) -> Result<Query, Box<Response>> {
    let values: BTreeMap<String, String> =
        form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let limit = match values.get("limit") {
        None => None,
        Some(text) => match text.trim().parse::<i64>() {
            Ok(limit) => Some(limit),
            Err(_) => return Err(Box::new(invalid_limit(text))),
        },
    };
    Ok(Query {
        provider: values.get("provider").cloned(),
        target_model_names: values.get("target_model_names").cloned(),
        purpose: values.get("purpose").cloned(),
        limit,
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

// These two routes hold the endpoint's own data plus proxy fields, never the body, so only the query and x-litellm-model header name a model
pub(super) fn model_hints(query: &Query, headers: &HeaderMap) -> ModelHints {
    ModelHints {
        body: None,
        query: query.model.clone(),
        header: headers
            .get("x-litellm-model")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    }
}

pub(super) fn typed(data: &JsonMap) -> JsonObject {
    let mut converted = JsonObject::new();
    for (name, value) in data {
        if let Ok(parsed) = serde_json::from_value::<TypedJson>(value.clone()) {
            converted.insert(name.clone(), parsed);
        }
    }
    converted
}

pub(super) fn untyped(data: &JsonObject) -> JsonMap {
    let value = serde_json::to_value(data).unwrap_or_default();
    match value {
        JsonValue::Object(map) => map,
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => JsonMap::new(),
    }
}

pub(super) fn read_kwargs(data: &JsonMap, provider: &str) -> ReadKwargs {
    ReadKwargs {
        custom_llm_provider: ReadProvider(provider.to_owned()),
        extra_headers: string_map(data.get("extra_headers")),
        extra_body: string_map(data.get("extra_body")),
        api_base: data
            .get("api_base")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        api_key: data
            .get("api_key")
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
            .map(SecretString::from),
        api_version: data
            .get("api_version")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        organization: data
            .get("organization")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        timeout: plain_timeout(data.get("timeout")).map(ReadTimeout::Plain),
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

fn string_map(input: Option<&JsonValue>) -> Option<BTreeMap<String, String>> {
    let fields = match input {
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
        .filter_map(|(name, field)| {
            let text = field.as_str()?;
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

fn plain_timeout(value: Option<&JsonValue>) -> Option<ReadTimeoutValue> {
    match value? {
        JsonValue::Number(number) => Some(ReadTimeoutValue::Number(number.clone())),
        JsonValue::String(text) => Some(ReadTimeoutValue::Text(text.clone())),
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Array(_) | JsonValue::Object(_) => None,
    }
}
