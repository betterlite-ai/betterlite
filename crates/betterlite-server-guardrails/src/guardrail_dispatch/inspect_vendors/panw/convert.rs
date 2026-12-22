use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::panw_prisma_airs::hooks::data::text;
use betterlite_guardrails::panw_prisma_airs::tool_scan::{ToolCall, ToolFunction};
use betterlite_guardrails::prisma_airs::inputs::Inputs;
use betterlite_guardrails::prisma_airs::request_data::{
    LitellmParams, LoggingObject, ModelCallDetails, ProxyServerRequest, RequestData, ResponsesInput,
};

use super::super::fields::{log_field, object_value};
use crate::guardrail_dispatch::scan_vendors::convert;
pub(crate) fn merge_inputs(mut inputs: GuardrailApiInputs, scanned: &Inputs) -> GuardrailApiInputs {
    let present = inputs.texts.is_some() || !scanned.texts.is_empty();
    inputs.texts = present.then(|| scanned.texts.clone());
    inputs.tool_calls = inputs
        .tool_calls
        .map(|entries| restore_tool_calls(entries, &scanned.tool_calls));
    inputs
}
fn restore_tool_calls(entries: Vec<GuardrailValue>, tools: &[ToolCall]) -> Vec<GuardrailValue> {
    entries
        .into_iter()
        .enumerate()
        .map(|(index, mut call)| {
            if let Some(function) = tools.get(index).and_then(|entry| entry.function.as_ref()) {
                update_tool_call(&mut call, function);
            }
            call
        })
        .collect()
}
fn update_tool_call(call: &mut GuardrailValue, function: &ToolFunction) {
    let Some(arguments) = function.arguments.as_deref() else {
        return;
    };
    let GuardrailValue::Object(call_fields) = call else {
        return;
    };
    let Some(GuardrailValue::Object(function_fields)) = call_fields.get_mut("function") else {
        return;
    };
    let unchanged = function_fields.get("arguments").is_some_and(|value| {
        if let GuardrailValue::Text(current) = value {
            current.as_str() == arguments
        } else {
            serde_json::to_string(value).is_ok_and(|encoded| encoded.as_str() == arguments)
        }
    });
    if !unchanged {
        function_fields.insert(
            "arguments".to_owned(),
            GuardrailValue::Text(arguments.to_owned()),
        );
    }
}
pub(crate) fn request_data(data: &Object) -> RequestData {
    RequestData {
        litellm_call_id: text(data, "litellm_call_id").map(str::to_owned),
        model: text(data, "model").map(str::to_owned),
        user: text(data, "user").map(str::to_owned),
        litellm_trace_id: text(data, "litellm_trace_id").map(str::to_owned),
        metadata: data.get("metadata").and_then(object_value).cloned(),
        mcp_tool_name: text(data, "mcp_tool_name").map(str::to_owned),
        name: text(data, "name").map(str::to_owned),
        arguments: data.get("arguments").cloned(),
        mcp_arguments: data.get("mcp_arguments").cloned(),
        mcp_server_name: text(data, "mcp_server_name").map(str::to_owned),
        server_name: text(data, "server_name").map(str::to_owned),
        server_id: text(data, "server_id").map(str::to_owned),
        proxy_server_request: data.get("proxy_server_request").and_then(object_value).map(
            |fields| ProxyServerRequest {
                url: text(fields, "url").map(str::to_owned),
            },
        ),
        instructions: text(data, "instructions").map(str::to_owned),
        input: data
            .get("input")
            .and_then(|value| convert::<GuardrailValue, ResponsesInput>(value).ok()),
    }
}
pub(crate) fn logging_object(data: &Object, log: Option<&GuardrailLogTarget>) -> LoggingObject {
    let base = log.and_then(|target| target.model_call_params.as_ref());
    let raw_metadata = base.and_then(|params| params.get("metadata"));
    let metadata = raw_metadata.and_then(object_value).cloned();
    LoggingObject {
        litellm_call_id: log_field(data, log, &["litellm_call_id"]),
        model: log_field(data, log, &["model"]),
        call_type: log_field(data, log, &["call_type", "litellm_call_type"]),
        model_call_details: Some(ModelCallDetails {
            litellm_params: Some(LitellmParams { metadata }),
        }),
    }
}
pub(crate) fn write_request_data(data: &mut Object, request: &RequestData) {
    let call_id = request.litellm_call_id.clone().map(GuardrailValue::Text);
    let metadata = request.metadata.clone().map(GuardrailValue::Object);
    let entries = [
        ("litellm_call_id", call_id),
        ("model", request.model.clone().map(GuardrailValue::Text)),
        ("metadata", metadata),
        ("arguments", request.arguments.clone()),
        ("mcp_arguments", request.mcp_arguments.clone()),
    ];
    for (key, value) in entries {
        if let Some(present) = value {
            data.insert(key.to_owned(), present);
        }
    }
}
