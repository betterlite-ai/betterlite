use std::collections::BTreeMap;

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_models::decisions::Json;
use opentelemetry::trace::Span;

use crate::langfuse_otel_attributes::llm_obs::LangfuseLLMObsOTELAttributes;
use crate::langfuse_otel_attributes::writer::set_langfuse_otel_attributes;
use crate::logging_success::request_redaction::redacted_messages_json;
use crate::otel::integrations::arize_attributes::set_attributes as set_arize_attributes;
use crate::otel::integrations::arize_messages::ArizeOtelAttributes;
use crate::otel::integrations::langtrace::LangtraceAttributes;
use crate::otel::integrations::weave_attributes::set_weave_otel_attributes;
use crate::otel::model::metadata::wire::MetadataMap;
use crate::otel::model::utils::coercion::OtelModelValue;
use crate::spend_bodies::redaction::should_redact_message_logging;
use crate::spend_bodies::support::Fields;

use super::content::set_content_attributes;
use super::context::{AttributeContext, InferenceCall};
use super::error::LegacyAttributesError;
use super::request::set_request_attributes;
use super::response::set_response_attributes;
use last_wins::LastWins;
use response::private_response;

mod last_wins;
mod private;
mod response;
mod tests;

pub(crate) const CALL_DETAIL_VENDORS: [&str; 3] = ["arize", "arize_phoenix", "weave_otel"];

pub fn set_attributes<S>(
    span: &mut S,
    context: &AttributeContext<'_>,
    kwargs: &MetadataMap,
    response: Option<&OtelModelValue>,
) -> Result<(), LegacyAttributesError>
where
    S: Span,
{
    set_event_attributes(
        span,
        context,
        kwargs,
        response,
        Settings::default().turn_off_message_logging,
    )
}

pub(crate) fn set_event_attributes<S>(
    span: &mut S,
    context: &AttributeContext<'_>,
    kwargs: &MetadataMap,
    response: Option<&OtelModelValue>,
    global: bool,
) -> Result<(), LegacyAttributesError>
where
    S: Span,
{
    let redact = redact_messages(kwargs, global);
    let vendor = context.callback_name.filter(|name| {
        CALL_DETAIL_VENDORS.contains(name) || matches!(*name, "langtrace" | "langfuse_otel")
    });
    if let Some(name) = vendor {
        if redact {
            return write_private_attributes(span, name, kwargs, response);
        }
        LastWins::write(span, |buffered| {
            write_vendor_attributes(buffered, name, kwargs, response, false);
        });
        return Ok(());
    }
    write_generic_attributes(span, context, kwargs, response, redact)
}

fn write_generic_attributes<S>(
    span: &mut S,
    context: &AttributeContext<'_>,
    kwargs: &MetadataMap,
    response: Option<&OtelModelValue>,
    redact: bool,
) -> Result<(), LegacyAttributesError>
where
    S: Span,
{
    let empty = MetadataMap::new();
    let payload = kwargs
        .get("standard_logging_object")
        .and_then(OtelModelValue::as_object)
        .ok_or(LegacyAttributesError::MissingStandardLoggingObject)?;
    let call = InferenceCall {
        kwargs,
        optional_params: kwargs
            .get("optional_params")
            .and_then(OtelModelValue::as_object)
            .unwrap_or(&empty),
        litellm_params: kwargs
            .get("litellm_params")
            .and_then(OtelModelValue::as_object)
            .unwrap_or(&empty),
        payload,
        response,
    };
    set_request_attributes(span, context, &call);
    if redact || !context.capture_mode.capture_in_span() {
        return Ok(());
    }
    set_content_attributes(span, context, &call);
    set_response_attributes(span, response);
    Ok(())
}

// Vendor writers also serialize chat messages and whole responses outside their passthrough checks.
fn write_private_attributes<S>(
    span: &mut S,
    name: &str,
    kwargs: &MetadataMap,
    response: Option<&OtelModelValue>,
) -> Result<(), LegacyAttributesError>
where
    S: Span,
{
    let project_details = CALL_DETAIL_VENDORS.contains(&name);
    let (mut request, reply) = if project_details {
        (
            private::request(kwargs),
            response.and_then(private::response),
        )
    } else {
        let redacted = response
            .map(|value| private_response(kwargs, value))
            .transpose()?;
        (redacted_prompt(kwargs), redacted)
    };
    if kwargs.contains_key("messages") {
        let messages = serde_json::from_value(serde_json::to_value(redacted_messages_json())?)?;
        request.insert("messages".to_owned(), messages);
    }
    LastWins::write(span, |buffered| {
        write_vendor_attributes(buffered, name, &request, reply.as_ref(), true);
        if project_details {
            private::identifiers(buffered, kwargs);
        }
    });
    Ok(())
}

fn redacted_prompt(kwargs: &MetadataMap) -> MetadataMap {
    let mut request = kwargs.clone();
    if let Some(OtelModelValue::Object(options)) = request.get_mut("optional_params") {
        options.remove("messages");
    }
    if let Some(OtelModelValue::Object(payload)) = request.get_mut("standard_logging_object") {
        if let Some(OtelModelValue::Object(params)) = payload.get_mut("model_parameters") {
            params.remove("instructions");
        }
        if let Some(OtelModelValue::Object(metadata)) = payload.get_mut("metadata")
            && let Some(OtelModelValue::Object(tool)) = metadata.get_mut("mcp_tool_call_metadata")
        {
            tool.remove("arguments");
        }
    }
    request
}

fn write_vendor_attributes<S>(
    span: &mut S,
    name: &str,
    kwargs: &MetadataMap,
    response: Option<&OtelModelValue>,
    redact: bool,
) where
    S: Span,
{
    let reply = response.unwrap_or(&OtelModelValue::Null(()));
    match name {
        "langtrace" => match reply.as_object() {
            Some(response_obj) => {
                LangtraceAttributes::set_langtrace_attributes(span, kwargs, response_obj);
            }
            // LiteLLM raises on None.get("id") after the request attributes, so no completion event
            None => write_langtrace_request(span, kwargs),
        },
        "langfuse_otel" => {
            let environment: BTreeMap<String, String> = BTreeMap::new();
            // LiteLLM runs the shared Arize attribute writer first, with the Langfuse message layout
            set_arize_attributes::<LangfuseLLMObsOTELAttributes, S>(span, kwargs, reply, redact);
            set_langfuse_otel_attributes(span, kwargs, response, &environment, redact);
        }
        "weave_otel" => {
            set_weave_otel_attributes(span, kwargs, reply, redact);
        }
        // ArizeLogger.set_attributes routes both Arize callbacks to _utils.set_attributes
        "arize" | "arize_phoenix" => {
            set_arize_attributes::<ArizeOtelAttributes, S>(span, kwargs, reply, redact);
        }
        _ => {}
    }
}

fn write_langtrace_request<S>(span: &mut S, kwargs: &MetadataMap)
where
    S: Span,
{
    let mut options = kwargs.clone();
    if let Some(optional) = kwargs
        .get("optional_params")
        .and_then(OtelModelValue::as_object)
    {
        options.extend(
            optional
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    let vendor = kwargs
        .get("litellm_params")
        .and_then(OtelModelValue::as_object)
        .and_then(|params| params.get("custom_llm_provider"))
        .and_then(OtelModelValue::as_str);
    LangtraceAttributes::set_request_attributes(span, &options, vendor);
}

pub(crate) fn redact_messages(kwargs: &MetadataMap, global: bool) -> bool {
    let litellm_params = json_fields(kwargs.get("litellm_params"));
    let dynamic_params = json_fields(kwargs.get("standard_callback_dynamic_params"));
    should_redact_message_logging(litellm_params.as_ref(), dynamic_params.as_ref(), global)
}

fn json_fields(value: Option<&OtelModelValue>) -> Option<Fields> {
    let encoded = serde_json::to_value(value?).ok()?;
    let decoded: Json = serde_json::from_value(encoded).ok()?;
    match decoded {
        Json::Object(fields) => Some(fields),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}
