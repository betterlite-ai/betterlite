#![cfg(test)]
#![expect(
    clippy::too_many_lines,
    reason = "each behavior test reads as one scenario"
)]

mod conversation;
mod fixtures;

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use crate::api::api_boundaries::ApiLimits;
use crate::api::messages_native_call::records::{McpExpansionCall, MessagesForwardCall};
use crate::api::messages_native_execute::entry::MessagesEntryResult;
use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::responses_mcp_discovery::records::{
    DiscoveryRequest, DiscoverySettings, GuardrailContext, McpRequestContext,
};
use crate::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use crate::api::responses_mcp_execute::ResponsesMcpExecute;
use crate::api::responses_mcp_selection::records::SelectionSettings;
use crate::api::responses_mcp_selection::selection::ResponsesMcpSelection;
use crate::api::responses_parameters::mcp_headers::McpHeaders;

use self::fixtures::{
    Harness, ScriptError, TestCatalog, TestListing, TestPermissions, TestRegistry, json, server,
    tool, tool_result,
};
use super::context::call_context;
use super::error::MessagesMcpError;
use super::service::MessagesMcp;
use super::{MAX_MCP_TOOL_USE_ITERATIONS, MessagesMcpBody, MessagesMcpInput, MessagesMcpResult};

type TestError = MessagesMcpError<ScriptError>;

const WEATHER_TOOL: &str = r#"{"name":"get_weather","description":"Get the weather","inputSchema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}"#;
const SUNNY_RESULT: &str = r#"{"content":[{"type":"text","text":"sunny"}],"isError":false}"#;

fn forward(tools: Option<Vec<Json>>, stream: bool) -> MessagesForwardCall {
    MessagesForwardCall {
        model: "claude-test".to_owned(),
        max_tokens: 256,
        messages: vec![user_message()],
        metadata: None,
        stop_sequences: None,
        stream,
        system: None,
        temperature: None,
        thinking: None,
        tool_choice: None,
        tools,
        top_k: None,
        top_p: None,
        api_key: None,
        api_base: None,
        client: None,
        custom_llm_provider: "anthropic".to_owned(),
        is_async: false,
        kwargs: IndexMap::new(),
    }
}

fn messages_input(call: MessagesForwardCall, container: Option<Json>) -> MessagesMcpInput {
    MessagesMcpInput {
        call: McpExpansionCall { call, container },
        discovery: DiscoveryRequest {
            secret_fields: None,
            user_api_key_auth: None,
            metadata: None,
            litellm_metadata: None,
            litellm_params: None,
            proxy_server_request: None,
            litellm_trace_id: None,
            litellm_call_id: Some("call-1".to_owned()),
            model: None,
            guardrails: None,
            guardrail_config: None,
        },
        permission_context: None,
        principal: PrincipalFacts::default(),
        proxy_logging: false,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    }
}

fn gateway_tool() -> Json {
    json(r#"{"type":"mcp","server_url":"litellm_proxy/mcp/weather","require_approval":"never"}"#)
}

fn weather_server() -> MCPServer {
    server(
        r#"{"server_id":"id-weather","name":"Weather","server_name":"weather","transport":"http"}"#,
    )
}

fn weather_tool() -> McpTool {
    tool(WEATHER_TOOL)
}

fn sunny_result() -> CallToolResult {
    tool_result(SUNNY_RESULT)
}

fn user_message() -> Json {
    json(r#"{"role":"user","content":"hi"}"#)
}

fn tool_use_reply(call_id: &str) -> Json {
    json(&format!(
        r#"{{"type":"message","role":"assistant","content":[{{"type":"tool_use","id":"{call_id}","name":"get_weather","input":{{"city":"Paris"}}}}],"stop_reason":"tool_use"}}"#
    ))
}

fn final_reply(text: &str) -> Json {
    json(&format!(
        r#"{{"type":"message","role":"assistant","content":[{{"type":"text","text":"{text}"}}],"stop_reason":"end_turn"}}"#
    ))
}

fn anthropic_tool() -> Json {
    json(
        r#"{"name":"get_weather","description":"Get the weather","input_schema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]},"type":"custom"}"#,
    )
}

fn tool_result_text(message: &Json) -> &str {
    let Json::Object(fields) = message else {
        panic!("a message is a JSON object");
    };
    let Some(Json::List(blocks)) = fields.get("content") else {
        panic!("a message carries content blocks");
    };
    let Some(block) = blocks.first() else {
        panic!("a tool result turn carries one block");
    };
    let Json::Object(block_fields) = block else {
        panic!("a content block is a JSON object");
    };
    let Some(Json::Text(text)) = block_fields.get("content") else {
        panic!("a tool result block carries its text");
    };
    text
}

async fn run(
    input: &MessagesMcpInput,
    harness: &Harness,
    listing: TestListing,
) -> Result<MessagesMcpResult, TestError> {
    let selection = ResponsesMcpSelection {
        registry: TestRegistry::new(harness.servers.clone()),
        toolsets: TestCatalog,
        permissions: TestPermissions,
        settings: SelectionSettings::default(),
        limits: ApiLimits::default(),
    };
    let discovery = ResponsesMcpDiscovery::new(
        listing,
        TestPermissions,
        TestRegistry::new(harness.servers.clone()),
        DiscoverySettings {
            header_name: "x-mcp-auth".to_owned(),
            tags: SelectionSettings::default(),
        },
        ApiLimits::default(),
    );
    let execute = ResponsesMcpExecute {
        port: harness,
        logging: harness,
        settings: Settings::default(),
        limits: ApiLimits::default(),
        prefixes: PrefixPolicy::default(),
        timeout: Duration::from_secs(1),
    };
    let service = MessagesMcp {
        selection: &selection,
        discovery: &discovery,
        execute: &execute,
        calls: harness,
        limits: ApiLimits::default(),
    };
    Box::pin(service.run(input)).await
}

#[tokio::test]
async fn native_mcp_tool_result() {
    let harness = Harness::new(
        vec![weather_server()],
        sunny_result(),
        vec![tool_use_reply("toolu_1"), final_reply("Sunny in Paris")],
    );
    let container = json(r#"{"id":"container_1"}"#);
    let custom_tool = json(
        r#"{"name":"lookup","description":"caller supplied","input_schema":{"type":"object"}}"#,
    );
    let mut call = forward(Some(vec![gateway_tool(), custom_tool.clone()]), false);
    call.temperature = Some(0.2_f64);
    let input = messages_input(call, Some(container.clone()));
    let result = Box::pin(run(
        &input,
        &harness,
        TestListing::new(vec![weather_tool()], vec![weather_server()]),
    ))
    .await
    .expect("the loop returns its last response");

    let MessagesMcpBody::Response(response) = result.body else {
        panic!("a non-streaming request returns a response");
    };
    assert_eq!(response, final_reply("Sunny in Paris"));
    assert!(result.diagnostics.is_empty());

    let calls = harness.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].model, "claude-test");
    assert_eq!(calls[0].max_tokens, 256);
    assert_eq!(calls[0].messages, vec![user_message()]);
    assert_eq!(calls[0].tools, Some(vec![anthropic_tool(), custom_tool]));
    assert_eq!(calls[0].temperature, Some(json("0.2")));
    assert_eq!(calls[0].skip_mcp, Some(Json::Bool(true)));
    assert_eq!(calls[0].container, Some(container));
    assert!(!calls[0].stream);
    assert_eq!(calls[1].messages.len(), 3);
    assert_eq!(calls[1].messages[0], user_message());
    assert_eq!(
        calls[1].messages[1],
        json(
            r#"{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"get_weather","input":{"city":"Paris"}}]}"#
        )
    );
    assert_eq!(
        calls[1].messages[2],
        json(
            r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"sunny"}]}"#
        )
    );
    assert_eq!(calls[1].tools, calls[0].tools);
    assert_eq!(calls[1].skip_mcp, Some(Json::Bool(true)));
    assert!(!calls[1].stream);

    let effects = harness.effects();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].server_name, "weather");
    assert_eq!(effects[0].name, "get_weather");
    assert_eq!(
        effects[0].arguments.get("city"),
        Some(&Json::Text("Paris".to_owned()))
    );
}

#[tokio::test]
async fn mcp_error_result() {
    let mut harness = Harness::new(
        vec![weather_server()],
        sunny_result(),
        vec![tool_use_reply("toolu_1"), final_reply("The tool failed")],
    );
    harness.status = Some(500);
    let input = messages_input(forward(Some(vec![gateway_tool()]), false), None);
    let result = Box::pin(run(
        &input,
        &harness,
        TestListing::new(vec![weather_tool()], vec![weather_server()]),
    ))
    .await
    .expect("the loop returns the response after the failed call");

    let MessagesMcpBody::Response(response) = result.body else {
        panic!("a non-streaming request returns a response");
    };
    assert_eq!(response, final_reply("The tool failed"));

    let calls = harness.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1].messages[2],
        json(
            r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"Tool call failed: MCP call failed with HTTP status 500"}]}"#
        )
    );
    assert_eq!(
        tool_result_text(&calls[1].messages[2]),
        "Tool call failed: MCP call failed with HTTP status 500"
    );
    assert_eq!(harness.effects().len(), 1);
    assert_eq!(harness.failures(), 0);
}

#[rstest]
#[case::end_turn(final_reply("hello"), false)]
#[case::missing_stop_reason(json(r#"{"content":[{"type":"text","text":"hello"}]}"#), false)]
#[case::non_text_stop_reason(
    json(r#"{"content":[{"type":"text","text":"hello"}],"stop_reason":7}"#),
    false
)]
#[case::tool_use_without_blocks(json(r#"{"content":[],"stop_reason":"tool_use"}"#), false)]
#[case::tool_use_without_object_blocks(
    json(r#"{"content":["tool_use",{"type":"text","text":"hello"}],"stop_reason":"tool_use"}"#),
    false
)]
#[case::streamed_final_response(final_reply("hello"), true)]
#[tokio::test]
async fn no_tool_use_stop(#[case] reply: Json, #[case] stream: bool) {
    let harness = Harness::new(vec![weather_server()], sunny_result(), vec![reply.clone()]);
    let input = messages_input(forward(Some(vec![gateway_tool()]), stream), None);
    let result = Box::pin(run(
        &input,
        &harness,
        TestListing::new(vec![weather_tool()], vec![weather_server()]),
    ))
    .await
    .expect("the loop returns without executing a tool");

    assert!(result.diagnostics.is_empty());
    let calls = harness.calls();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].stream);
    assert!(harness.effects().is_empty());
    assert_eq!(harness.failures(), 0);

    if stream {
        let MessagesMcpBody::Stream(mut frames) = result.body else {
            panic!("a streaming request wraps the final response");
        };
        let mut events = Vec::new();
        while let Some(frame) = frames
            .next_chunk()
            .await
            .expect("the fake stream yields frames")
        {
            events.push(String::from_utf8(frame).expect("a frame is UTF-8"));
        }
        assert!(
            events
                .first()
                .is_some_and(|event| event.starts_with("event: message_start"))
        );
        assert!(
            events
                .last()
                .is_some_and(|event| event.starts_with("event: message_stop"))
        );
    } else {
        let MessagesMcpBody::Response(response) = result.body else {
            panic!("a non-streaming request returns the response");
        };
        assert_eq!(response, reply);
    }
}

#[tokio::test]
async fn mcp_iteration_limit() {
    let replies = vec![tool_use_reply("toolu_1"); MAX_MCP_TOOL_USE_ITERATIONS.saturating_add(1)];
    let harness = Harness::new(vec![weather_server()], sunny_result(), replies);
    let input = messages_input(forward(Some(vec![gateway_tool()]), false), None);
    let result = Box::pin(run(
        &input,
        &harness,
        TestListing::new(vec![weather_tool()], vec![weather_server()]),
    ))
    .await
    .expect("the cap returns the last response instead of failing");

    assert_eq!(
        harness.calls().len(),
        MAX_MCP_TOOL_USE_ITERATIONS.saturating_add(1)
    );
    assert_eq!(harness.effects().len(), MAX_MCP_TOOL_USE_ITERATIONS);
    assert_eq!(result.diagnostics.len(), 1);
    assert_eq!(result.diagnostics[0].level, "warning");
    assert_eq!(
        result.diagnostics[0].message,
        format!(
            "MCP tool loop hit its {MAX_MCP_TOOL_USE_ITERATIONS} iteration cap for model claude-test; returning the last response"
        )
    );
    let MessagesMcpBody::Response(response) = result.body else {
        panic!("a non-streaming request returns the response");
    };
    assert_eq!(response, tool_use_reply("toolu_1"));
}

enum Loaded {
    Settings(i64),
    Rejected,
}

#[rstest]
#[case::unset_defaults("", &[], Loaded::Settings(4096))]
#[case::default_max_tokens_environment_override(
    "",
    &[("DEFAULT_MAX_TOKENS", "2048")],
    Loaded::Settings(2048)
)]
#[case::default_max_tokens_empty_environment("", &[("DEFAULT_MAX_TOKENS", "")], Loaded::Settings(4096))]
#[case::default_max_tokens_environment_variables_table(
    "environment_variables:\n  DEFAULT_MAX_TOKENS: \"3072\"\n",
    &[],
    Loaded::Settings(4096)
)]
#[case::invalid_default_max_tokens_is_rejected("", &[("DEFAULT_MAX_TOKENS", "4k")], Loaded::Rejected)]
fn loads_settings(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: Loaded,
) {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let loaded = ConfigLoader { lookup }.load(source);
    match expected {
        Loaded::Rejected => {
            let Err(error) = loaded else {
                panic!("a value that is not an integer fails the load")
            };
            assert!(error.to_string().contains("DEFAULT_MAX_TOKENS"), "{error}");
        }
        Loaded::Settings(default_max_tokens) => {
            let config = loaded.expect("the mcp handler reads only known keys");
            assert_eq!(
                config.litellm_settings.default_max_tokens,
                default_max_tokens
            );
        }
    }
}

#[tokio::test]
async fn pass_through_without_mcp_tools() {
    let custom_tool = json(
        r#"{"name":"lookup","description":"caller supplied","input_schema":{"type":"object"}}"#,
    );
    let harness = Harness::new(Vec::new(), sunny_result(), vec![final_reply("hello")]);
    let input = messages_input(forward(Some(vec![custom_tool.clone()]), false), None);
    let result = Box::pin(run(
        &input,
        &harness,
        TestListing::new(Vec::new(), Vec::new()),
    ))
    .await
    .expect("a request without an mcp reference reaches the provider once");

    let MessagesMcpBody::Response(response) = result.body else {
        panic!("a non-streaming request returns the response");
    };
    assert_eq!(response, final_reply("hello"));

    let calls = harness.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tools, Some(vec![custom_tool]));
    assert_eq!(calls[0].skip_mcp, Some(Json::Bool(true)));
    assert!(harness.effects().is_empty());
}

#[tokio::test]
async fn mcp_tool_requiring_approval_returns_the_response() {
    let approval_tool = json(
        r#"{"type":"mcp","server_url":"litellm_proxy/mcp/weather","require_approval":"always"}"#,
    );
    let custom_tool = json(
        r#"{"name":"lookup","description":"caller supplied","input_schema":{"type":"object"}}"#,
    );
    let harness = Harness::new(
        vec![weather_server()],
        sunny_result(),
        vec![tool_use_reply("toolu_1")],
    );
    let input = messages_input(
        forward(Some(vec![approval_tool, custom_tool.clone()]), false),
        None,
    );
    let result = Box::pin(run(
        &input,
        &harness,
        TestListing::new(vec![weather_tool()], vec![weather_server()]),
    ))
    .await
    .expect("a request awaiting approval returns the tool_use response");

    let MessagesMcpBody::Response(response) = result.body else {
        panic!("a non-streaming request returns the response");
    };
    assert_eq!(response, tool_use_reply("toolu_1"));

    let calls = harness.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tools, Some(vec![anthropic_tool(), custom_tool]));
    assert_eq!(calls[0].skip_mcp, Some(Json::Bool(true)));
    assert!(harness.effects().is_empty());
}

#[tokio::test]
async fn tool_call_without_a_name_returns_the_response() {
    let reply = json(
        r#"{"type":"message","role":"assistant","content":[{"type":"tool_use","id":"toolu_1","input":{"city":"Paris"}}],"stop_reason":"tool_use"}"#,
    );
    let harness = Harness::new(vec![weather_server()], sunny_result(), vec![reply.clone()]);
    let input = messages_input(forward(Some(vec![gateway_tool()]), false), None);
    let result = Box::pin(run(
        &input,
        &harness,
        TestListing::new(vec![weather_tool()], vec![weather_server()]),
    ))
    .await
    .expect("a skipped tool call returns the tool_use response");

    let MessagesMcpBody::Response(response) = result.body else {
        panic!("a non-streaming request returns the response");
    };
    assert_eq!(response, reply);

    let calls = harness.calls();
    assert_eq!(calls.len(), 1);
    assert!(harness.effects().is_empty());
}

#[test]
fn call_context_carries_the_request_facts() {
    let mut metadata = IndexMap::new();
    metadata.insert("guardrail".to_owned(), Json::Text("checked".to_owned()));
    let mut context = McpRequestContext {
        user_api_key_auth: None,
        headers: McpHeaders {
            auth_header: None,
            server_auth_headers: None,
            oauth2_headers: None,
            raw_headers: None,
        },
        request_tags: vec![
            Json::Text("team-a".to_owned()),
            json("7"),
            Json::Text("team-b".to_owned()),
            Json::Null,
        ],
        litellm_trace_id: Some("trace-1".to_owned()),
        litellm_call_id: Some("call-1".to_owned()),
        guardrail_context: GuardrailContext {
            model: Some("claude-test".to_owned()),
            metadata,
        },
    };
    let mut input = messages_input(forward(None, false), None);
    input.principal.key_alias = Some("alias".to_owned());
    input.proxy_logging = true;
    input.key_header_name = Some("x-litellm-key".to_owned());
    input.upstream_header_names = vec!["x-upstream".to_owned()];

    let call = call_context(&context, &input);

    assert_eq!(call.tags, vec!["team-a".to_owned(), "team-b".to_owned()]);
    assert_eq!(call.call_id.as_deref(), Some("call-1"));
    assert_eq!(call.trace_id.as_deref(), Some("trace-1"));
    assert_eq!(call.principal.key_alias.as_deref(), Some("alias"));
    assert!(call.auth.is_none());
    assert_eq!(
        call.guardrail_context,
        BTreeMap::from([
            ("model".to_owned(), Json::Text("claude-test".to_owned())),
            ("metadata".to_owned(), json(r#"{"guardrail":"checked"}"#)),
        ])
    );
    assert!(call.proxy_logging);
    assert_eq!(call.key_header_name.as_deref(), Some("x-litellm-key"));
    assert_eq!(call.upstream_header_names, vec!["x-upstream".to_owned()]);

    // resolve_guardrail_context leaves model out when kwargs never named one
    context.guardrail_context.model = None;
    let without_model = call_context(&context, &input);
    assert_eq!(
        without_model.guardrail_context,
        BTreeMap::from([("metadata".to_owned(), json(r#"{"guardrail":"checked"}"#))])
    );
}

#[tokio::test]
async fn guardrail_context_reaches_the_executor_across_rounds() {
    let harness = Harness::new(
        vec![weather_server()],
        sunny_result(),
        vec![
            tool_use_reply("toolu_1"),
            tool_use_reply("toolu_2"),
            final_reply("done"),
        ],
    );
    let mut input = messages_input(forward(Some(vec![gateway_tool()]), false), None);
    input.discovery.guardrails = Some(vec![Json::Text("pii".to_owned())]);
    input.discovery.guardrail_config = Some(IndexMap::from([(
        "pii".to_owned(),
        Json::Text("block".to_owned()),
    )]));
    let result = Box::pin(run(
        &input,
        &harness,
        TestListing::new(vec![weather_tool()], vec![weather_server()]),
    ))
    .await
    .expect("two tool rounds end on the final reply");

    let MessagesMcpBody::Response(response) = result.body else {
        panic!("a non-streaming request returns the response");
    };
    assert_eq!(response, final_reply("done"));

    let expected = BTreeMap::from([
        ("model".to_owned(), Json::Text("claude-test".to_owned())),
        (
            "metadata".to_owned(),
            json(r#"{"guardrails":["pii"],"guardrail_config":{"pii":"block"}}"#),
        ),
    ]);
    let effects = harness.effects();
    assert_eq!(effects.len(), 2);
    assert_eq!(effects[0].guardrail_context, expected);
    assert_eq!(effects[1].guardrail_context, expected);
}

#[test]
fn into_entry_keeps_the_response() {
    let result = MessagesMcpResult {
        body: MessagesMcpBody::Response(final_reply("hello")),
        diagnostics: Vec::new(),
    };
    match result.into_entry() {
        MessagesEntryResult::Response(response) => assert_eq!(response, final_reply("hello")),
        MessagesEntryResult::Stream(_) | MessagesEntryResult::None => {
            panic!("a response body enters the entry as that response")
        }
    }
}
