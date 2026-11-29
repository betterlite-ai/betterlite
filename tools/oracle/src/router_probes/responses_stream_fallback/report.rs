use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_router::fallback_observations::error_info::fallback_error_info;
use betterlite_router::responses_stream_fallback::adoption::StreamItem;
use betterlite_router::responses_stream_fallback::error::ResponsesStreamFallbackError;
use betterlite_router::responses_stream_fallback::identity::StreamIdentity;
use betterlite_router::responses_stream_fallback::ports::Launch;
use betterlite_router::router_predicates::JsonMap;
use serde::{Deserialize, Serialize};

use crate::router_probes::error::OperationError;

use super::wire::UsageField;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fields {
    pub(super) events: Vec<EventField>,
    pub(super) error: Option<ErrorField>,
    pub(super) closes: Vec<String>,
    pub(super) launches: Vec<LaunchField>,
    pub(super) wrapper: WrapperField,
}

// one event the wrapper yielded, with the usage and hidden params it carried
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct EventField {
    pub(super) kind: String,
    pub(super) response_id: Option<String>,
    pub(super) delta: Option<String>,
    pub(super) usage: Option<UsageField>,
    pub(super) hidden: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ErrorField {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) code: Option<String>,
}

// the MidStreamFallbackError the wrapper handed the fallback walk
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FailureField {
    pub(super) status_code: u16,
    pub(super) generated_content: String,
    pub(super) is_pre_first_chunk: bool,
    pub(super) model: String,
    pub(super) provider: String,
}

// one request the wrapper made to the fallback walk, with its failure as the walk saw it
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LaunchField {
    pub(super) model_group: String,
    pub(super) fallbacks: Json,
    pub(super) context_window_fallbacks: Json,
    pub(super) content_policy_fallbacks: Json,
    pub(super) include_fallback_errors: bool,
    pub(super) disable_fallbacks: bool,
    pub(super) body: JsonObject,
    pub(super) failure: FailureField,
}

// the wrapper's identity after the stream ended
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WrapperField {
    pub(super) model: String,
    pub(super) provider: Option<String>,
    pub(super) hidden_params: JsonObject,
    pub(super) adopted: bool,
    pub(super) completed_response_id: Option<String>,
}

// the event the probe reports for one streamed item: its type, ids, text, usage and hidden params
pub(super) fn event_field(item: StreamItem) -> Result<EventField, OperationError> {
    let shape = event_shape(&item.event)?;
    let (response_id, usage) = match shape.response {
        Some(response) => (Some(response.id), response.usage),
        None => (None, None),
    };
    Ok(EventField {
        kind: shape.kind,
        response_id,
        delta: shape.delta,
        usage,
        hidden: item.hidden.unwrap_or_default(),
    })
}

// the event as the wire spells it, read back through the fields the probe reports
fn event_shape(event: &ResponsesAPIStreamingResponse) -> Result<EventShape, OperationError> {
    let payload = serde_json::to_string(event).map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })?;
    serde_json::from_str(&payload).map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })
}

#[derive(Deserialize)]
struct EventShape {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    response: Option<ResponseShape>,
    #[serde(default)]
    delta: Option<String>,
}

#[derive(Deserialize)]
struct ResponseShape {
    id: String,
    #[serde(default)]
    usage: Option<UsageField>,
}

// the error the stream ended with, read the way get_fallback_error_info reads the raised exception
pub(super) fn error_field(
    error: &ResponsesStreamFallbackError,
) -> Result<ErrorField, OperationError> {
    let ResponsesStreamFallbackError::Raised { class } = error else {
        return Err(OperationError::InvalidRequest {
            message: error.to_string(),
        });
    };
    let info = fallback_error_info(class);
    Ok(ErrorField {
        kind: info.error_type,
        code: info.code,
    })
}

pub(super) fn launch_field(launch: &Launch) -> Result<LaunchField, OperationError> {
    let ErrorClass::MidStreamFallback(details) = &launch.failure else {
        return Err(OperationError::InvalidRequest {
            message: String::from(
                "the fallback walk started from a failure that is not mid-stream",
            ),
        });
    };
    Ok(LaunchField {
        model_group: launch.model_group.clone(),
        fallbacks: launch.fallbacks.clone(),
        context_window_fallbacks: launch.context_window_fallbacks.clone(),
        content_policy_fallbacks: launch.content_policy_fallbacks.clone(),
        include_fallback_errors: launch.include_fallback_errors,
        disable_fallbacks: launch.disable_fallbacks,
        body: body(&launch.kwargs),
        failure: FailureField {
            status_code: details.original_status.0,
            generated_content: details.generated_content.clone(),
            is_pre_first_chunk: details.is_pre_first_chunk,
            model: details.context.model.clone().unwrap_or_default(),
            provider: details.context.provider.clone().unwrap_or_default(),
        },
    })
}

// the kwargs the reference's fallback call carries, without the router's own two bookkeeping keys
const EXCLUDED: [&str; 2] = ["original_function", "litellm_trace_id"];

fn body(kwargs: &JsonMap) -> JsonObject {
    kwargs
        .iter()
        .filter(|(key, _value)| !EXCLUDED.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

pub(super) fn wrapper_field(identity: &StreamIdentity<'_>) -> Result<WrapperField, OperationError> {
    let completed_response_id = match identity.completed_response {
        Some(event) => Some(response_id(event)?),
        None => None,
    };
    Ok(WrapperField {
        model: identity.model.to_owned(),
        provider: identity.provider.map(str::to_owned),
        hidden_params: identity.hidden_params.clone(),
        adopted: identity.adopted,
        completed_response_id,
    })
}

fn response_id(event: &ResponsesAPIStreamingResponse) -> Result<String, OperationError> {
    event_shape(event)?
        .response
        .map(|response| response.id)
        .ok_or_else(|| OperationError::InvalidRequest {
            message: String::from("the completed response carries no response object"),
        })
}
