use std::collections::BTreeMap;

use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_create::call::ResponsesCreateCall;
use crate::api::responses_create_http::config::Headers;
use crate::api::responses_provider_selection::ParameterMap;

pub const ROUTE: &str = "responses";

// litellm.responses' legacy positional order; litellm.aresponses' omits allowed_openai_params
const SYNC_PARAMETERS: &str = "input model include instructions max_output_tokens prompt metadata \
parallel_tool_calls previous_response_id reasoning store background stream temperature text \
text_format tool_choice tools top_p truncation user service_tier safety_identifier extra_headers \
extra_query extra_body timeout allowed_openai_params custom_llm_provider";
const ASYNC_PARAMETERS: &str = "input model include instructions max_output_tokens prompt metadata \
parallel_tool_calls previous_response_id reasoning store background stream temperature text \
text_format tool_choice tools top_p truncation user service_tier safety_identifier extra_headers \
extra_query extra_body timeout custom_llm_provider";

const REQUIRED_PARAMETERS: [&str; 2] = ["input", "model"];
const MODEL: &str = "model";
const ARESPONSES: &str = "aresponses";
const API_KEY: &str = "api_key";
const API_BASE: &str = "api_base";
const BASE_URL: &str = "base_url";
const EXTRA_HEADERS: &str = "extra_headers";
const CUSTOM_PROVIDER: &str = "custom_llm_provider";
const STREAM: &str = "stream";

// The legacy signature a public call binds against; aresponses' omits allowed_openai_params
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicSignature {
    Sync,
    Async,
}

impl PublicSignature {
    fn parameters(self) -> std::str::Split<'static, char> {
        match self {
            Self::Sync => SYNC_PARAMETERS.split(' '),
            Self::Async => ASYNC_PARAMETERS.split(' '),
        }
    }

    fn has(self, name: &str) -> bool {
        self.parameters().any(|known| known == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicDecline {
    Binding,
    Model,
    Request,
}

// The route context PublicDispatch builds for the accelerator: provider and model as the caller declared them
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicContext {
    pub route: &'static str,
    pub provider: Option<String>,
    pub model: String,
}

// The native projection of a public call: every bound field except kwargs, the extras, and the connection fields
#[derive(Debug, Clone)]
pub struct PublicProjection {
    pub parameters: BTreeMap<String, JsonValue>,
    pub kwargs: ParameterMap,
    pub connection: PublicConnection,
}

// The projection's provider-facing values: model, stream, key, base and headers read as dispatch.py reads them
#[derive(Debug, Clone)]
pub struct PublicConnection {
    pub model: String,
    pub stream: Option<bool>,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub custom_llm_provider: Option<String>,
    pub extra_headers: Option<Headers>,
}

impl PublicProjection {
    // The create call the native entrypoint runs; a null or missing input is the route's required-parameter error
    pub fn create_call(&self) -> Result<ResponsesCreateCall, PublicDecline> {
        let mut encoded = IndexMap::with_capacity(self.parameters.len());
        for (name, value) in &self.parameters {
            let value = transcode(value).map_err(|_error| PublicDecline::Request)?;
            encoded.insert(name.clone(), value);
        }
        let mut call: ResponsesCreateCall =
            transcode(&Json::Object(encoded)).map_err(|_error| PublicDecline::Request)?;
        call.api_key = self.connection.api_key.clone();
        call.api_base = self.connection.api_base.clone();
        call.kwargs = self.kwargs.clone();
        Ok(call)
    }
}

#[derive(Debug, Clone)]
pub enum PublicChoice {
    Native(PublicProjection),
    Python,
}

// PublicDispatch's constructor arguments: the sync dispatcher bypasses the accelerator on an exact internal flag
#[derive(Debug, Clone, Copy)]
pub struct PublicDispatch {
    pub signature: PublicSignature,
    pub bypass_internal_async: bool,
}

impl PublicDispatch {
    #[must_use]
    pub const fn sync() -> Self {
        Self {
            signature: PublicSignature::Sync,
            bypass_internal_async: true,
        }
    }

    #[must_use]
    pub const fn asynchronous() -> Self {
        Self {
            signature: PublicSignature::Async,
            bypass_internal_async: false,
        }
    }

    pub fn call(&self, args: &[JsonValue], keyword: &BTreeMap<String, JsonValue>) -> PublicChoice {
        match public_request(self.signature, args, keyword) {
            Ok(projection) if self.bypass_internal_async && internal_async(&projection.kwargs) => {
                PublicChoice::Python
            }
            Ok(projection) => PublicChoice::Native(projection),
            Err(_decline) => PublicChoice::Python,
        }
    }
}

// litellm.responses: the Python fallback runs when the binding, the model or the bypass declines the native path
pub fn responses(
    dispatch: &PublicDispatch,
    args: &[JsonValue],
    keyword: &BTreeMap<String, JsonValue>,
) -> PublicChoice {
    dispatch.call(args, keyword)
}

// litellm.aresponses: the async launcher never bypasses the accelerator
pub fn aresponses(
    dispatch: &PublicDispatch,
    args: &[JsonValue],
    keyword: &BTreeMap<String, JsonValue>,
) -> PublicChoice {
    dispatch.call(args, keyword)
}

#[must_use]
pub fn public_context(request: &PublicProjection) -> PublicContext {
    PublicContext {
        route: ROUTE,
        provider: request.connection.custom_llm_provider.clone(),
        model: request.connection.model.clone(),
    }
}

// _public_request: signature.bind plus apply_defaults, then the projection the accelerator receives
pub fn public_request(
    signature: PublicSignature,
    args: &[JsonValue],
    keyword: &BTreeMap<String, JsonValue>,
) -> Result<PublicProjection, PublicDecline> {
    let fields = bind(signature, args, keyword)?;
    let Some(JsonValue::Text(model)) = fields.get(MODEL) else {
        return Err(PublicDecline::Model);
    };
    let kwargs = extras(signature, keyword);
    let connection = PublicConnection {
        model: model.clone(),
        stream: optional_bool(fields.get(STREAM)),
        api_key: optional_text(kwargs.get(API_KEY)).map(SecretString::from),
        api_base: optional_text(kwargs.get(API_BASE))
            .filter(|value| !value.is_empty())
            .or_else(|| optional_text(kwargs.get(BASE_URL))),
        custom_llm_provider: optional_text(fields.get(CUSTOM_PROVIDER)),
        extra_headers: headers(fields.get(EXTRA_HEADERS))?,
    };
    Ok(PublicProjection {
        parameters: fields,
        kwargs,
        connection,
    })
}

// inspect.Signature.bind, then apply_defaults: every unbound field starts null and **kwargs starts empty
fn bind(
    signature: PublicSignature,
    args: &[JsonValue],
    keyword: &BTreeMap<String, JsonValue>,
) -> Result<BTreeMap<String, JsonValue>, PublicDecline> {
    let mut fields = BTreeMap::new();
    for (index, value) in args.iter().enumerate() {
        let Some(name) = signature.parameters().nth(index) else {
            return Err(PublicDecline::Binding);
        };
        fields.insert(name.to_owned(), value.clone());
    }
    for (name, value) in keyword {
        if signature.has(name) {
            if fields.contains_key(name) {
                return Err(PublicDecline::Binding);
            }
            fields.insert(name.clone(), value.clone());
        }
    }
    if !REQUIRED_PARAMETERS
        .iter()
        .all(|name| fields.contains_key(*name))
    {
        return Err(PublicDecline::Binding);
    }
    for name in signature.parameters() {
        fields.entry(name.to_owned()).or_insert(JsonValue::Null);
    }
    Ok(fields)
}

fn extras(signature: PublicSignature, keyword: &BTreeMap<String, JsonValue>) -> ParameterMap {
    keyword
        .iter()
        .filter(|(name, _value)| !signature.has(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn internal_async(kwargs: &ParameterMap) -> bool {
    matches!(kwargs.get(ARESPONSES), Some(JsonValue::Bool(true)))
}

fn optional_text(value: Option<&JsonValue>) -> Option<String> {
    match value {
        Some(JsonValue::Text(text)) => Some(text.clone()),
        Some(JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_))
        | Some(JsonValue::Object(_))
        | None => None,
    }
}

fn optional_bool(value: Option<&JsonValue>) -> Option<bool> {
    match value {
        Some(JsonValue::Bool(flag)) => Some(*flag),
        Some(JsonValue::Null | JsonValue::Text(_) | JsonValue::Number(_) | JsonValue::Array(_))
        | Some(JsonValue::Object(_))
        | None => None,
    }
}

// optional_mapping: a mapping survives whole; the wire headers must hold strings
fn headers(value: Option<&JsonValue>) -> Result<Option<Headers>, PublicDecline> {
    let Some(JsonValue::Object(fields)) = value else {
        return Ok(None);
    };
    fields
        .iter()
        .map(|(name, value)| match value {
            JsonValue::Text(text) => Ok((name.clone(), text.clone())),
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_) => Err(PublicDecline::Request),
        })
        .collect::<Result<Headers, PublicDecline>>()
        .map(Some)
}
