use std::io;

use betterlite_openai::api::responses_objects::sdk::unions::McpAllowedToolsValue;
use serde::Serialize;

use crate::api::api_boundaries::{ApiBoundariesInput, ApiLimitError, ApiLimits, ItemsBoundary};
use crate::api::responses_mcp_selection::tools::McpToolConfig;

use super::error::ResponsesMcpDiscoveryPreparationError;
use super::records::{DiscoveryRequest, ResponsesMcpDiscoveryInput};

mod tests;

// every list and payload below is cloned or indexed, so their counts and encoded bytes are capped first
pub(super) fn check_input<Auth>(
    limits: &ApiLimits,
    input: &ResponsesMcpDiscoveryInput<Auth>,
) -> Result<(), ResponsesMcpDiscoveryPreparationError> {
    check_counts(limits, input)?;
    let mut cap = PayloadCap {
        seen: 0,
        cap: limits.max_json_bytes,
    };
    for tool in input.tools.iter().chain(&input.gateway_tools) {
        cap.encode(tool)?;
    }
    if let Some(context) = &input.permission_context {
        cap.encode(context)?;
    }
    check_request(&input.request, &mut cap)
}

fn check_counts<Auth>(
    limits: &ApiLimits,
    input: &ResponsesMcpDiscoveryInput<Auth>,
) -> Result<(), ResponsesMcpDiscoveryPreparationError> {
    check_items(limits, input.tools.len())?;
    check_items(limits, input.gateway_tools.len())?;
    if let Some(guardrails) = &input.request.guardrails {
        check_items(limits, guardrails.len())?;
    }
    for tool in input.tools.iter().chain(&input.gateway_tools) {
        check_items(limits, allowed_name_count(tool))?;
    }
    Ok(())
}

fn check_items(
    limits: &ApiLimits,
    count: usize,
) -> Result<(), ResponsesMcpDiscoveryPreparationError> {
    limits.check(ApiBoundariesInput::Items(ItemsBoundary {
        known_count: count,
    }))?;
    Ok(())
}

// the allowed tool names one request tool may carry
fn allowed_name_count(tool: &McpToolConfig) -> usize {
    match &tool.allowed_tools {
        Some(McpAllowedToolsValue::List(names)) => names.len(),
        Some(McpAllowedToolsValue::McpToolFilter(filter)) => {
            filter.tool_names.as_ref().map_or(0, Vec::len)
        }
        None => 0,
    }
}

fn check_request<Auth>(
    request: &DiscoveryRequest<Auth>,
    cap: &mut PayloadCap,
) -> Result<(), ResponsesMcpDiscoveryPreparationError> {
    if let Some(secret_fields) = &request.secret_fields {
        cap.encode(secret_fields)?;
    }
    for bucket in [request.metadata.as_ref(), request.litellm_metadata.as_ref()]
        .into_iter()
        .flatten()
    {
        cap.encode(&bucket.fields)?;
    }
    if let Some(params) = &request.litellm_params {
        cap.encode(params)?;
    }
    if let Some(proxy) = &request.proxy_server_request {
        cap.encode(proxy)?;
    }
    for text in [
        &request.litellm_trace_id,
        &request.litellm_call_id,
        &request.model,
    ]
    .into_iter()
    .flatten()
    {
        cap.encode(text)?;
    }
    if let Some(guardrails) = &request.guardrails {
        cap.encode(guardrails)?;
    }
    if let Some(config) = &request.guardrail_config {
        cap.encode(config)?;
    }
    Ok(())
}

// a serialization sink that keeps no bytes and refuses as soon as the input passes its JSON cap
struct PayloadCap {
    seen: usize,
    cap: usize,
}

impl PayloadCap {
    fn encode<T>(&mut self, value: &T) -> Result<(), ResponsesMcpDiscoveryPreparationError>
    where
        T: Serialize + ?Sized,
    {
        if let Err(source) = serde_json::to_writer(&mut *self, value) {
            if self.seen > self.cap {
                return Err(ResponsesMcpDiscoveryPreparationError::Limit(
                    ApiLimitError::JsonTooLarge {
                        observed: self.seen,
                        limit: self.cap,
                    },
                ));
            }
            return Err(ResponsesMcpDiscoveryPreparationError::Payload(source));
        }
        Ok(())
    }
}

impl io::Write for PayloadCap {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        self.seen = self.seen.saturating_add(chunk.len());
        if self.seen > self.cap {
            return Err(io::Error::other(
                "the mcp discovery input is over its JSON byte cap",
            ));
        }
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
