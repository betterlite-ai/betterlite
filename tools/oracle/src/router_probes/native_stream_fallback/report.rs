use betterlite_error::error::ErrorClass;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::chat_stream_fallback::ports::Launch;
use betterlite_router::fallback_observations::error_info::fallback_error_info;
use betterlite_router::native_stream_fallback::NativeStreamFallbackError;
use betterlite_router::router_predicates::JsonMap;
use serde::{Deserialize, Serialize};

use crate::router_probes::error::OperationError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fields {
    pub(super) events: Vec<String>,
    pub(super) error: Option<ErrorField>,
    pub(super) closes: Vec<String>,
    pub(super) launches: Vec<LaunchField>,
    pub(super) wrapper: WrapperField,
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
    pub(super) model: Option<String>,
    pub(super) hidden_params: JsonObject,
    pub(super) adopted: bool,
}

pub(super) fn error_field(error: &NativeStreamFallbackError) -> Result<ErrorField, OperationError> {
    let NativeStreamFallbackError::Raised { class } = error else {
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

pub(super) fn launch_field(launch: &Launch) -> LaunchField {
    let (status_code, generated_content, is_pre_first_chunk) =
        if let ErrorClass::MidStreamFallback(details) = &launch.failure {
            (
                details.original_status.0,
                details.generated_content.clone(),
                details.is_pre_first_chunk,
            )
        } else {
            (launch.failure.metadata().status_code, String::new(), false)
        };
    LaunchField {
        model_group: launch.model_group.clone(),
        body: body(&launch.kwargs),
        status_code,
        generated_content,
        is_pre_first_chunk,
    }
}

const EXCLUDED: [&str; 2] = ["original_function", "litellm_trace_id"];

fn body(kwargs: &JsonMap) -> JsonObject {
    kwargs
        .iter()
        .filter(|(key, _value)| !EXCLUDED.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}
