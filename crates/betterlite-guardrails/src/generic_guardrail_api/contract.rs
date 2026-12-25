use std::collections::BTreeMap;
use std::time::TryFromFloatSecsError;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;

use super::{GenericGuardrailAPI, GenericGuardrailAPIError, extract_user_api_key_metadata};
use crate::generic_guardrail_contracts::headers::{
    HeaderContext, InboundRequestContext, LiteParamsContext, LoggingObjectContext,
    ModelCallDetailsContext, extract_inbound_headers,
};
use crate::generic_guardrail_contracts::{
    GenericGuardrailAPIRequest, GenericGuardrailAPIResponse, GuardrailInputType,
};
use crate::guardrail_base::GuardrailBase;
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use crate::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use crate::guardrail_message_scope::Object;
use crate::guardrail_selection::gate::GuardrailSelection as _;
use crate::unified_dispatch::flags::{
    STREAMING_END_OF_STREAM_ONLY, STREAMING_SAMPLING_RATE, STREAMING_TRANSFORM_MODE,
    transform_mode_value,
};

pub const GENERIC_GUARDRAIL_NAME: &str = "generic_guardrail_api";
pub const LITELLM_VERSION: &str = "1.105.1";

#[derive(Debug, thiserror::Error)]
pub enum GenericApiBuildError {
    #[error("api_base is required; set GENERIC_GUARDRAIL_API_BASE or configure api_base")]
    MissingApiBase,
    #[error("streaming_sampling_rate must be >= 1")]
    InvalidSamplingRate,
    #[error("the Generic Guardrail API timeout is not a representable duration")]
    UnrepresentableTimeout(#[source] TryFromFloatSecsError),
}

#[derive(Debug, Clone)]
pub struct GenericApiGuardrail {
    pub generic: GenericGuardrailAPI,
    pub extra_headers: Vec<String>,
    pub guardrail_name: Option<String>,
}

impl GuardrailContract for GenericApiGuardrail {
    async fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        data: &mut Object,
        kind: GuardrailInputType,
        log_target: Option<&mut GuardrailLogTarget>,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        let req = request(self, &inputs, data, kind, log_target.as_deref())?;
        match self.generic.apply_guardrail(req).await {
            Ok(response) => Ok(inputs_from_response(response)),
            Err(GenericGuardrailAPIError::Blocked { reason }) => {
                Err(blocked_failure(&reason, GENERIC_GUARDRAIL_NAME))
            }
            Err(error) => Err(GuardrailFailure::Other(format!(
                "Generic Guardrail API failed: {error}"
            ))),
        }
    }

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        let settings = &self.generic.settings;
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(settings.streaming_end_of_stream_only),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(u64::from(settings.streaming_sampling_rate)),
            ),
            (
                STREAMING_TRANSFORM_MODE.to_owned(),
                transform_mode_value(settings.streaming_transform_mode),
            ),
        ])
    }
}

// LiteLLM reads the dynamic extra_body through the guardrail's name alone
fn dynamic_selector(guardrail_name: Option<String>) -> GuardrailBase {
    GuardrailBase {
        settings: GuardrailSettings {
            guardrail_name,
            supported_event_hooks: None,
            event_hook: None,
            default_on: false,
            mask_request_content: false,
            mask_response_content: false,
            violation_message_template: None,
            end_session_after_n_fails: None,
            on_violation: None,
            realtime_violation_message: None,
            on_sensitive_data: None,
            sensitive_data_route_to_model: None,
            sticky_session_routing: true,
            run_in_parallel: false,
            scan_raw_request: false,
            only_scan_new_messages: false,
            timeout: None,
            switches: GuardrailSwitches::default(),
        },
        mode: None,
    }
}

fn request(
    guard: &GenericApiGuardrail,
    inputs: &GuardrailApiInputs,
    data: &Object,
    kind: GuardrailInputType,
    log: Option<&GuardrailLogTarget>,
) -> Result<GenericGuardrailAPIRequest, GuardrailFailure> {
    let empty = Object::new();
    let provider_params = dynamic_selector(guard.guardrail_name.clone())
        .dynamic_request_body_params(object_at(data, "body").unwrap_or(&empty))?;
    let (litellm_call_id, litellm_trace_id) = call_and_trace_ids(log);
    // metadata values are strings in LiteLLM's TypedDict, so a value of another type names no field it reads
    let litellm_metadata = metadata_strings(data.get("litellm_metadata"));
    let metadata = metadata_strings(data.get("metadata"));
    Ok(GenericGuardrailAPIRequest {
        input_type: kind,
        litellm_call_id,
        litellm_trace_id,
        structured_messages: inputs.structured_messages.clone(),
        images: inputs.images.clone(),
        tools: inputs.tools.clone(),
        texts: inputs.texts.clone(),
        request_data: extract_user_api_key_metadata(&litellm_metadata, &metadata),
        request_headers: extract_inbound_headers(
            &inbound_context(data, log),
            Some(guard.extra_headers.as_slice()),
        ),
        litellm_version: Some(LITELLM_VERSION.to_owned()),
        provider_params: Some(provider_params),
        tool_calls: inputs.tool_calls.clone(),
        model: inputs.model.clone(),
    })
}

fn object_at<'data>(data: &'data Object, name: &str) -> Option<&'data Object> {
    match data.get(name) {
        Some(GuardrailValue::Object(entries)) => Some(entries),
        Some(
            GuardrailValue::Null
            | GuardrailValue::Boolean(_)
            | GuardrailValue::SignedInteger(_)
            | GuardrailValue::UnsignedInteger(_)
            | GuardrailValue::Decimal(_)
            | GuardrailValue::Text(_)
            | GuardrailValue::Array(_),
        )
        | None => None,
    }
}

fn header_context(context: &Object) -> HeaderContext {
    HeaderContext {
        headers: object_at(context, "headers").cloned(),
    }
}

fn text_array(value: Option<&GuardrailValue>) -> Option<Vec<String>> {
    let GuardrailValue::Array(items) = value? else {
        return None;
    };
    let names: Vec<String> = items
        .iter()
        .filter_map(|item| match item {
            GuardrailValue::Text(name) => Some(name.clone()),
            GuardrailValue::Null
            | GuardrailValue::Boolean(_)
            | GuardrailValue::SignedInteger(_)
            | GuardrailValue::UnsignedInteger(_)
            | GuardrailValue::Decimal(_)
            | GuardrailValue::Array(_)
            | GuardrailValue::Object(_) => None,
        })
        .collect();
    (!names.is_empty()).then_some(names)
}

fn lite_params_context(params: Option<&Object>) -> Option<LiteParamsContext> {
    let entries = params?;
    Some(LiteParamsContext {
        metadata: object_at(entries, "metadata").map(header_context),
        extra_headers: text_array(entries.get("extra_headers")),
    })
}

fn logging_context(log: Option<&GuardrailLogTarget>) -> Option<LoggingObjectContext> {
    let params = log?.litellm_params.as_ref()?;
    Some(LoggingObjectContext {
        model_call_details: Some(ModelCallDetailsContext {
            litellm_params: lite_params_context(Some(params)),
        }),
    })
}

fn inbound_context(data: &Object, log: Option<&GuardrailLogTarget>) -> InboundRequestContext {
    InboundRequestContext {
        proxy_server_request: object_at(data, "proxy_server_request").map(header_context),
        headers: object_at(data, "headers").cloned(),
        metadata: object_at(data, "metadata").map(header_context),
        litellm_metadata: object_at(data, "litellm_metadata").map(header_context),
        litellm_params: lite_params_context(object_at(data, "litellm_params")),
        logging_obj: logging_context(log),
    }
}

fn metadata_strings(value: Option<&GuardrailValue>) -> BTreeMap<String, Option<String>> {
    let Some(GuardrailValue::Object(values)) = value else {
        return BTreeMap::new();
    };
    values
        .iter()
        .filter_map(|(name, entry)| match entry {
            GuardrailValue::Text(text) => Some((name.clone(), Some(text.clone()))),
            GuardrailValue::Null => Some((name.clone(), None)),
            GuardrailValue::Boolean(_)
            | GuardrailValue::SignedInteger(_)
            | GuardrailValue::UnsignedInteger(_)
            | GuardrailValue::Decimal(_)
            | GuardrailValue::Array(_)
            | GuardrailValue::Object(_) => None,
        })
        .collect()
}

#[must_use]
pub fn log_text(log: Option<&GuardrailLogTarget>, name: &str) -> Option<String> {
    match log?.litellm_params.as_ref()?.get(name) {
        Some(GuardrailValue::Text(value)) => Some(value.clone()),
        _ => None,
    }
}

#[must_use]
pub fn call_and_trace_ids(log: Option<&GuardrailLogTarget>) -> (Option<String>, Option<String>) {
    (
        log_text(log, "litellm_call_id"),
        log_text(log, "litellm_trace_id"),
    )
}

fn inputs_from_response(response: GenericGuardrailAPIResponse) -> GuardrailApiInputs {
    // the generic API already puts the caller's rows back where the scan returned none
    let images = response.images.filter(|values| !values.is_empty());
    let tools = response.tools.filter(|values| !values.is_empty());
    GuardrailApiInputs {
        texts: Some(response.texts.unwrap_or_default()),
        images,
        tools,
        tool_calls: None,
        structured_messages: response.structured_messages,
        model: None,
        stream_holdback_chars: response
            .stream_holdback_chars
            .map(|values| values.into_iter().map(i64::from).collect()),
    }
}

fn blocked_failure(reason: &str, guardrail_name: &'static str) -> GuardrailFailure {
    let message = match reason.strip_prefix(": ") {
        Some(text) if !text.is_empty() => text.to_owned(),
        _ => "Content violates policy".to_owned(),
    };
    GuardrailFailure::GuardrailRaised {
        guardrail_name: Some(guardrail_name.to_owned()),
        message,
        wrap_default_message: false,
        status_code: 400,
        blocked_content: true,
    }
}
