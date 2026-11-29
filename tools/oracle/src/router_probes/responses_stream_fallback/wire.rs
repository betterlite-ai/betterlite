use std::collections::{BTreeMap, VecDeque};

use betterlite_error::error::details::RateLimitDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_router::chat_stream_fallback::ports::{StreamFailure, mid_stream_failure};
use betterlite_router::responses_stream_fallback::adoption::StreamItem;
use betterlite_router::router_predicates::JsonMap;
use serde::{Deserialize, Serialize};

use crate::router_probes::error::OperationError;

use super::PROVIDER;

// one item a scripted stream yields: a Responses event, or the failure that ends the stream
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Step {
    Created {
        response_id: String,
    },
    Completed {
        response_id: String,
        #[serde(default)]
        usage: Option<UsageField>,
    },
    Delta {
        delta: String,
    },
    Failure {
        message: String,
        #[serde(default)]
        generated_content: String,
        #[serde(default)]
        is_pre_first_chunk: bool,
    },
}

// one provider stream the probe scripts: the first attempt's, or the fallback walk's answer
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stream {
    #[serde(default)]
    pub(super) hidden: JsonObject,
    #[serde(default)]
    pub(super) steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Payload {
    pub(super) model: String,
    pub(super) input: String,
    pub(super) primary: Stream,
    pub(super) fallback: Stream,
}

// the usage counts a terminal event reports; serde keeps LiteLLM's keys under field names the denied struct_field_names lint accepts
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct UsageField {
    #[serde(rename = "input_tokens")]
    pub(super) input: i64,
    #[serde(rename = "output_tokens")]
    pub(super) output: i64,
    #[serde(rename = "total_tokens")]
    pub(super) total: i64,
}

// the wrapper's kwargs: the model and the input the continuation rewrite reads
pub(super) fn request(input: &Payload) -> JsonMap {
    let mut kwargs = JsonMap::new();
    kwargs.insert(String::from("model"), Json::Text(input.model.clone()));
    kwargs.insert(String::from("input"), Json::Text(input.input.clone()));
    kwargs
}

// a provider stream's script: each step yields its event or fails the way LiteLLM's wrapper reports
pub(super) fn script(model: &str, steps: &[Step]) -> Result<Script, OperationError> {
    let mut script = VecDeque::new();
    for step in steps {
        let served = match step {
            Step::Created { response_id } => Ok(StreamItem {
                event: lifecycle("created", response_id, None)?,
                hidden: None,
            }),
            Step::Completed { response_id, usage } => Ok(StreamItem {
                event: lifecycle("completed", response_id, *usage)?,
                hidden: Some(JsonObject::new()),
            }),
            Step::Delta { delta } => Ok(StreamItem {
                event: delta_event(delta)?,
                hidden: None,
            }),
            Step::Failure {
                message,
                generated_content,
                is_pre_first_chunk,
            } => Err(mid_stream_failure(
                failure_class(message, model),
                generated_content.clone(),
                *is_pre_first_chunk,
                model,
                Some(PROVIDER),
            )),
        };
        script.push_back(served);
    }
    Ok(script)
}

type Script = VecDeque<Result<StreamItem, StreamFailure>>;

// one lifecycle event as the wire spells it, with usage only on the terminal one
fn lifecycle(
    kind: &str,
    response_id: &str,
    usage: Option<UsageField>,
) -> Result<ResponsesAPIStreamingResponse, OperationError> {
    let usage = usage.map_or_else(String::new, |counts| {
        format!(
            r#","usage":{{"input_tokens":{},"output_tokens":{},"total_tokens":{}}}"#,
            counts.input, counts.output, counts.total
        )
    });
    let payload = [
        "{\"type\":\"response.",
        kind,
        "\",\"response\":{\"id\":\"",
        response_id,
        "\",\"created_at\":1,\"output\":[]",
        usage.as_str(),
        "}}",
    ]
    .concat();
    serde_json::from_str(&payload).map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })
}

fn delta_event(delta: &str) -> Result<ResponsesAPIStreamingResponse, OperationError> {
    let quoted = serde_json::to_string(delta).map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })?;
    let payload = [
        "{\"type\":\"response.output_text.delta\",\"item_id\":\"item-1\",\"output_index\":0,\"content_index\":0,\"delta\":",
        quoted.as_str(),
        "}",
    ]
    .concat();
    serde_json::from_str(&payload).map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })
}

// the provider error a failure step raises, in the shape LiteLLM's exception carries it
fn failure_class(message: &str, model: &str) -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: ErrorContext {
            message: message.to_owned(),
            model: Some(model.to_owned()),
            provider: Some(PROVIDER.to_owned()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        },
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::new(),
    }))
}

// the fallback walk's second launch: the probe scripts one answer, so this only guards the call
pub(super) fn exhausted(model: &str) -> StreamFailure {
    mid_stream_failure(
        failure_class("exhausted", model),
        String::new(),
        false,
        model,
        Some(PROVIDER),
    )
}
