use std::collections::{BTreeMap, VecDeque};

use betterlite_error::error::details::RateLimitDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::chat_stream_fallback::ports::{StreamFailure, mid_stream_failure};
use betterlite_router::native_stream_fallback::ports::FallbackResponse;
use betterlite_router::native_stream_fallback::testing::{CloseLog, ScriptedFallback};
use betterlite_router::router_predicates::JsonMap;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::PROVIDER;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Step {
    Data {
        data: String,
    },
    Failure {
        message: String,
        #[serde(default)]
        generated_content: String,
        #[serde(default)]
        is_pre_first_chunk: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stream {
    #[serde(default)]
    pub(super) hidden: JsonObject,
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) steps: Vec<Step>,
}

impl Stream {
    pub(super) fn resolved_model(&self, default: &str) -> String {
        self.model.clone().unwrap_or_else(|| default.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Payload {
    pub(super) model: String,
    pub(super) input: String,
    pub(super) can_fall_back: bool,
    pub(super) primary: Stream,
    pub(super) fallback: Stream,
}

pub(super) fn request(input: &Payload) -> JsonMap {
    let mut kwargs = JsonMap::new();
    kwargs.insert(String::from("model"), Json::Text(input.model.clone()));
    let mut message = IndexMap::new();
    message.insert(String::from("role"), Json::Text(String::from("user")));
    message.insert(String::from("content"), Json::Text(input.input.clone()));
    kwargs.insert(
        String::from("messages"),
        Json::List(vec![Json::Object(message)]),
    );
    if input.can_fall_back {
        kwargs.insert(
            String::from("fallbacks"),
            Json::List(vec![Json::Text(String::from("probe-fallback"))]),
        );
    }
    let mut metadata = IndexMap::new();
    metadata.insert(String::from("model_group"), Json::Text(input.model.clone()));
    metadata.insert(String::from("model_group_alias"), Json::Null);
    kwargs.insert(String::from("litellm_metadata"), Json::Object(metadata));
    kwargs
}

pub(super) fn script(model: &str, steps: &[Step]) -> Script {
    let mut script = VecDeque::new();
    for step in steps {
        let served = match step {
            Step::Data { data } => Ok(data.clone().into_bytes()),
            Step::Failure {
                message,
                generated_content,
                is_pre_first_chunk,
            } => Err(mid_stream_failure(
                rate_limit(message, model),
                generated_content.clone(),
                *is_pre_first_chunk,
                model,
                Some(PROVIDER),
            )),
        };
        script.push_back(served);
    }
    script
}

pub(super) type Script = VecDeque<Result<Vec<u8>, StreamFailure>>;

pub(super) fn fallback_response(input: &Payload, log: &CloseLog) -> FallbackResponse {
    let resolved = input.fallback.resolved_model(&input.model);
    FallbackResponse::Stream(Box::new(ScriptedFallback {
        steps: script(&resolved, &input.fallback.steps),
        model: resolved,
        hidden: input.fallback.hidden.clone(),
        log: log.clone(),
    }))
}

pub(super) fn rate_limit(message: &str, model: &str) -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: context(message, model),
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::new(),
    }))
}

fn context(message: &str, model: &str) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: Some(model.to_owned()),
        provider: Some(PROVIDER.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}
