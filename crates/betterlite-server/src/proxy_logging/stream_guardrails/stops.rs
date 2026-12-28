use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_guardrails::guardrail_message_scope::stream_chunk_events::stream_item_value;
use betterlite_guardrails::unified_dispatch::emit::{HttpErrorDetail, StreamHttpError};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::PipelineExecutionResult;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;

use crate::guardrails::callback_caps::errors::{ModifiedResponseError, ProxyHookError};
use crate::guardrails::pipeline_execution::result::{
    PipelineResultContext, handle_pipeline_result,
};
use crate::guardrails::proxy_stream_wrapper::env::PipelineStop;
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;

// LiteLLM's _pipeline_gated_stream hands _handle_pipeline_result the buffered chunks as original_response
pub(super) fn handled_result(
    context: &PipelineResultContext<'_>,
    result: &PipelineExecutionResult,
    request_data: &mut RequestData,
    policy_name: &str,
    original_response: &[StreamItem],
) -> Result<(), ProxyHookError> {
    let mut data: JsonMap = convert(request_data)?;
    let buffered: Vec<GuardrailValue> = original_response.iter().map(stream_item_value).collect();
    let original: JsonValue = convert(&buffered)?;
    let handled = handle_pipeline_result(context, result, &mut data, policy_name, Some(&original));
    *request_data = convert::<_, OpaqueParams>(&data)?.0;
    handled
}

// The gate answers a ModifyResponseException with block chunks and an HTTPException with an error chunk; anything else ends the stream
pub(super) fn pipeline_stop(error: ProxyHookError, request_data: &RequestData) -> PipelineStop {
    match error {
        ProxyHookError::ModifyResponse(modified) => match modify_failure(*modified, request_data) {
            Ok(failure) => PipelineStop::ModifyResponse(Box::new(failure)),
            Err(unconverted) => PipelineStop::Error(StreamWrapError::from(unconverted)),
        },
        ProxyHookError::Http { status, detail } => PipelineStop::Http(StreamHttpError {
            status_code: status,
            detail: http_detail(detail),
        }),
        other @ (ProxyHookError::Proxy(_)
        | ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_)) => PipelineStop::Error(StreamWrapError::from(other)),
    }
}

// LiteLLM raises the pipeline block with a dict detail, which the hook error carries as its JSON text
fn http_detail(detail: String) -> HttpErrorDetail {
    match serde_json::from_str::<OpaqueParams>(&detail) {
        Ok(fields) => HttpErrorDetail::Object(fields.0),
        Err(_not_an_object) => HttpErrorDetail::Text(detail),
    }
}

// LiteLLM's ModifyResponseException carries the request data it was raised with
pub(crate) fn modify_failure(
    modified: ModifiedResponseError,
    request_data: &RequestData,
) -> Result<ModifyResponseFailure, ProxyHookError> {
    Ok(ModifyResponseFailure {
        message: modified.message,
        model: modified.model,
        request_data: request_data.clone(),
        guardrail_name: modified.guardrail_name,
        detection_info: convert(&modified.detection_info)?,
        original_response: modified
            .original_response
            .as_ref()
            .map(convert)
            .transpose()?,
    })
}
