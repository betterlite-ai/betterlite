use super::wire::UsageField;
use crate::router_probes::error::OperationError;
use betterlite_error::error::ErrorClass;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_router::chat_stream_fallback::ports::Launch;
use betterlite_router::fallback_observations::error_info::fallback_error_info;
use betterlite_router::responses_stream_fallback::adoption::StreamItem;
use betterlite_router::responses_stream_fallback::{ResponsesStreamFallbackError, StreamIdentity};
use betterlite_router::router_predicates::JsonMap;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fields {
    pub(super) events: Vec<EventField>,
    pub(super) error: Option<ErrorField>,
    pub(super) closes: Vec<String>,
    pub(super) launches: Vec<LaunchField>,
    pub(super) wrapper: WrapperField,
}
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LaunchField {
    pub(super) model_group: String,
    pub(super) body: JsonObject,
    pub(super) status_code: u16,
    pub(super) generated_content: String,
    pub(super) is_pre_first_chunk: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WrapperField {
    pub(super) provider: Option<String>,
    pub(super) hidden_params: JsonObject,
    pub(super) adopted: bool,
    pub(super) completed_response_id: Option<String>,
}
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
        body: body(&launch.kwargs),
        status_code: details.original_status.0,
        generated_content: details.generated_content.clone(),
        is_pre_first_chunk: details.is_pre_first_chunk,
    })
}
const EXCLUDED: [&str; 2] = ["original_function", "litellm_trace_id"];
fn body(kwargs: &JsonMap) -> JsonObject {
    kwargs
        .iter()
        .filter(|(key, _value)| !EXCLUDED.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}
pub(super) fn wrapper_field(identity: &StreamIdentity<'_>) -> Result<WrapperField, OperationError> {
    let completed_response_id = identity.completed_response.map(response_id).transpose()?;
    Ok(WrapperField {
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
            message: String::from("the completed response has no response object"),
        })
}
