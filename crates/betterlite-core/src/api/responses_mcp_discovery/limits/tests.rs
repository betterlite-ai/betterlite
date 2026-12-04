#![cfg(test)]

use std::collections::BTreeMap;
#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt as _;
#[cfg(unix)]
use std::path::PathBuf;

use betterlite_openai::api::responses_objects::sdk::tools::McpToolFilter;
use betterlite_openai::api::responses_objects::sdk::unions::McpAllowedToolsValue;
use rstest::rstest;

use super::super::error::ResponsesMcpDiscoveryPreparationError;
use super::super::records::{DiscoveryRequest, ResponsesMcpDiscoveryInput};
use super::{PayloadCap, check_input};

use crate::api::api_boundaries::{ApiLimitError, ApiLimits};
use crate::api::responses_mcp_selection::records::McpPermissionContext;
use crate::api::responses_mcp_selection::tools::McpToolConfig;

fn request_json(source: &str) -> DiscoveryRequest<String> {
    serde_json::from_str(source).unwrap()
}

fn empty_input() -> ResponsesMcpDiscoveryInput<String> {
    ResponsesMcpDiscoveryInput {
        request: request_json("{}"),
        tools: Vec::new(),
        gateway_tools: Vec::new(),
        permission_context: None,
    }
}

fn tool_config(source: &str) -> McpToolConfig {
    serde_json::from_str(source).unwrap()
}

fn limits(max_json_bytes: usize, max_items: usize) -> ApiLimits {
    ApiLimits {
        max_json_bytes,
        max_event_bytes: 1024 * 1024,
        max_items,
    }
}

const TOOL: &str = r#"{"type":"mcp","server_url":"litellm_proxy/mcp/weather"}"#;

#[derive(Clone, Copy)]
enum PayloadField {
    Tool,
    GatewayTool,
    Permission,
    SecretFields,
    Metadata,
    LitellmMetadata,
    ParentParams,
    ProxyServerRequest,
    LitellmTraceId,
    LitellmCallId,
    Model,
    Guardrails,
    GuardrailConfig,
}

fn capped(field: PayloadField) -> (ResponsesMcpDiscoveryInput<String>, usize) {
    let mut input = empty_input();
    let size = match field {
        PayloadField::Tool => {
            let config = tool_config(TOOL);
            let size = serde_json::to_vec(&config).unwrap().len();
            input.tools = vec![config];
            size
        }
        PayloadField::GatewayTool => {
            let config = tool_config(TOOL);
            let size = serde_json::to_vec(&config).unwrap().len();
            input.gateway_tools = vec![config];
            size
        }
        PayloadField::Permission => {
            let context = McpPermissionContext::default();
            let size = serde_json::to_vec(&context).unwrap().len();
            input.permission_context = Some(context);
            size
        }
        PayloadField::SecretFields => {
            let request = request_json(r#"{"secret_fields":{"raw_headers":{"x-mcp-auth":"s"}}}"#);
            let size = serde_json::to_vec(request.secret_fields.as_ref().unwrap())
                .unwrap()
                .len();
            input.request = request;
            size
        }
        PayloadField::Metadata => {
            let request = request_json(r#"{"metadata":{"team":"payments"}}"#);
            let size = serde_json::to_vec(&request.metadata.as_ref().unwrap().fields)
                .unwrap()
                .len();
            input.request = request;
            size
        }
        PayloadField::LitellmMetadata => {
            let request = request_json(r#"{"litellm_metadata":{"team":"payments"}}"#);
            let size = serde_json::to_vec(&request.litellm_metadata.as_ref().unwrap().fields)
                .unwrap()
                .len();
            input.request = request;
            size
        }
        PayloadField::ParentParams => {
            let request = request_json(r#"{"litellm_params":{"metadata":{"team":"payments"}}}"#);
            let size = serde_json::to_vec(request.litellm_params.as_ref().unwrap())
                .unwrap()
                .len();
            input.request = request;
            size
        }
        PayloadField::ProxyServerRequest => {
            let request =
                request_json(r#"{"proxy_server_request":{"headers":{"user-agent":"sdk/1.2"}}}"#);
            let size = serde_json::to_vec(request.proxy_server_request.as_ref().unwrap())
                .unwrap()
                .len();
            input.request = request;
            size
        }
        PayloadField::LitellmTraceId => {
            let request = request_json(r#"{"litellm_trace_id":"trace-1"}"#);
            let size = serde_json::to_vec(request.litellm_trace_id.as_ref().unwrap())
                .unwrap()
                .len();
            input.request = request;
            size
        }
        PayloadField::LitellmCallId => {
            let request = request_json(r#"{"litellm_call_id":"call-1"}"#);
            let size = serde_json::to_vec(request.litellm_call_id.as_ref().unwrap())
                .unwrap()
                .len();
            input.request = request;
            size
        }
        PayloadField::Model => {
            let request = request_json(r#"{"model":"gpt-x"}"#);
            let size = serde_json::to_vec(request.model.as_ref().unwrap())
                .unwrap()
                .len();
            input.request = request;
            size
        }
        PayloadField::Guardrails => {
            let request = request_json(r#"{"guardrails":["a","b"]}"#);
            let size = serde_json::to_vec(request.guardrails.as_ref().unwrap())
                .unwrap()
                .len();
            input.request = request;
            size
        }
        PayloadField::GuardrailConfig => {
            let request = request_json(r#"{"guardrail_config":{"p":"q"}}"#);
            let size = serde_json::to_vec(request.guardrail_config.as_ref().unwrap())
                .unwrap()
                .len();
            input.request = request;
            size
        }
    };
    (input, size)
}

#[rstest]
#[case::tool(PayloadField::Tool)]
#[case::gateway_tool(PayloadField::GatewayTool)]
#[case::permission(PayloadField::Permission)]
#[case::secret_fields(PayloadField::SecretFields)]
#[case::metadata(PayloadField::Metadata)]
#[case::litellm_metadata(PayloadField::LitellmMetadata)]
#[case::parent_params(PayloadField::ParentParams)]
#[case::proxy_server_request(PayloadField::ProxyServerRequest)]
#[case::litellm_trace_id(PayloadField::LitellmTraceId)]
#[case::litellm_call_id(PayloadField::LitellmCallId)]
#[case::model(PayloadField::Model)]
#[case::guardrails(PayloadField::Guardrails)]
#[case::guardrail_config(PayloadField::GuardrailConfig)]
#[test]
fn payload_caps_reject_one_byte_over(#[case] field: PayloadField) {
    let (input, size) = capped(field);
    let cap = size.saturating_sub(1);
    let error = check_input(&limits(cap, 1024), &input).unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpDiscoveryPreparationError::Limit(ApiLimitError::JsonTooLarge {
            observed,
            limit,
        }) if observed == size && limit == cap
    ));
    check_input(&limits(size, 1024), &input).unwrap();
}

#[test]
fn a_cumulative_payload_over_the_cap_is_rejected() {
    let config = tool_config(TOOL);
    let size = serde_json::to_vec(&config).unwrap().len();
    let total = size.saturating_mul(2);
    let mut input = empty_input();
    input.tools = vec![config.clone(), config];
    let cap = total.saturating_sub(1);
    let error = check_input(&limits(cap, 1024), &input).unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpDiscoveryPreparationError::Limit(ApiLimitError::JsonTooLarge {
            observed,
            limit,
        }) if observed == total && limit == cap
    ));
}

#[derive(Clone, Copy)]
enum CountField {
    Tools,
    GatewayTools,
    Guardrails,
    AllowedNames,
    FilterNames,
}

fn counted(field: CountField) -> ResponsesMcpDiscoveryInput<String> {
    let mut input = empty_input();
    match field {
        CountField::Tools => {
            input.tools = vec![tool_config(TOOL), tool_config(TOOL)];
        }
        CountField::GatewayTools => {
            input.gateway_tools = vec![tool_config(TOOL), tool_config(TOOL)];
        }
        CountField::Guardrails => {
            input.request = request_json(r#"{"guardrails":["a","b"]}"#);
        }
        CountField::AllowedNames => {
            let config = McpToolConfig {
                allowed_tools: Some(McpAllowedToolsValue::List(vec![
                    "a".to_owned(),
                    "b".to_owned(),
                ])),
                ..tool_config(TOOL)
            };
            input.tools = vec![config];
        }
        CountField::FilterNames => {
            let config = McpToolConfig {
                allowed_tools: Some(McpAllowedToolsValue::McpToolFilter(Box::new(
                    McpToolFilter {
                        read_only: None,
                        tool_names: Some(vec!["a".to_owned(), "b".to_owned()]),
                        extra: BTreeMap::new(),
                    },
                ))),
                ..tool_config(TOOL)
            };
            input.tools = vec![config];
        }
    }
    input
}

#[rstest]
#[case::tools(CountField::Tools)]
#[case::gateway_tools(CountField::GatewayTools)]
#[case::guardrails(CountField::Guardrails)]
#[case::allowed_names(CountField::AllowedNames)]
#[case::filter_names(CountField::FilterNames)]
#[test]
fn count_caps_reject_more_items(#[case] field: CountField) {
    let input = counted(field);
    let error = check_input(&limits(1024 * 1024, 1), &input).unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpDiscoveryPreparationError::Limit(ApiLimitError::TooManyItems {
            observed: 2,
            limit: 1,
        })
    ));
}

#[test]
fn an_empty_input_fits_a_zero_cap() {
    check_input(&limits(0, 0), &empty_input()).unwrap();
}

#[test]
fn a_tool_without_allowed_names_counts_zero() {
    let config = McpToolConfig {
        allowed_tools: Some(McpAllowedToolsValue::McpToolFilter(Box::new(
            McpToolFilter {
                read_only: None,
                tool_names: None,
                extra: BTreeMap::new(),
            },
        ))),
        ..tool_config(TOOL)
    };
    let mut input = empty_input();
    input.tools = vec![config];
    check_input(&limits(1024, 1), &input).unwrap();
}

// a path that is not valid UTF-8 fails to serialize before writing any byte
#[cfg(unix)]
#[test]
fn a_serializer_failure_is_a_payload_error() {
    let payload = PathBuf::from(OsString::from_vec(vec![0xFF_u8]));
    let mut cap = PayloadCap { seen: 16, cap: 16 };
    let error = cap.encode(&payload).unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpDiscoveryPreparationError::Payload(_)
    ));
}

#[cfg(unix)]
#[test]
fn an_over_cap_serializer_failure_is_a_limit_error() {
    let payload = PathBuf::from(OsString::from_vec(vec![0xFF_u8]));
    let mut cap = PayloadCap { seen: 17, cap: 16 };
    let error = cap.encode(&payload).unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpDiscoveryPreparationError::Limit(ApiLimitError::JsonTooLarge {
            observed: 17,
            limit: 16,
        })
    ));
}
