#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_loop::records::ChatMcpLoopResult;
use betterlite_core::api::responses_mcp_discovery::{AllowedServersRequest, McpToolListing};
use betterlite_core::api::responses_mcp_execute::McpToolExecution;
use betterlite_core::api::responses_mcp_execute::logging::ExecutionLog;
use betterlite_core::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_mcp::rest_access::headers::{ServerAuthHeader, server_auth_header};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatError;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use tokio::runtime::Builder;
use tokio::time::sleep;
use uuid::Uuid;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::{CallError, plain_error};
use crate::completion_call::error::CompletionCallError;
use crate::completion_call::ports::McpLoopRunner as _;
use crate::completion_request::call::PreparedCompletion;
use crate::mcp_loop::convert::{AuthType, McpServerSettings, resolve_servers};
use crate::mcp_loop::enrich_prepared;
use crate::mcp_loop::error::McpLoopSetupError;
use crate::mcp_loop::outcome::outcome_of_loop;
use crate::mcp_loop::runner::ChatMcpRunner;
use crate::mcp_loop::service::McpService;

use support::{
    RawMcpServer, ScriptedTarget, completion, empty_delta, fixed_clock, kwargs, prepared, runner,
    settings, stream_chunk, stream_content, stream_reply, stream_tool_calls, tool, tool_call,
    transports,
};

fn content_of(answer: &Json) -> String {
    let Some(Json::List(choices)) = support::field(answer, "choices") else {
        panic!("the answer carries choices");
    };
    let message = support::field(&choices[0], "message").expect("the choice carries a message");
    match support::field(message, "content").expect("the message carries content") {
        Json::Text(text) => text.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            panic!("the content is text")
        }
    }
}

fn provider_fields(answer: &Json) -> Option<&Json> {
    let Some(Json::List(choices)) = support::field(answer, "choices") else {
        return None;
    };
    let message = support::field(choices.first()?, "message")?;
    support::field(message, "provider_specific_fields")
}

fn request_has_text(request: &RequestMap, needle: &str) -> bool {
    serde_json::to_string(request)
        .expect("the request serializes")
        .contains(needle)
}

fn skipped(request: &RequestMap, stream: bool) -> bool {
    request.get("_skip_mcp_handler") == Some(&Json::Bool(true))
        && request.get("stream") == Some(&Json::Bool(stream))
}

fn number(value: f64) -> Json {
    Json::Number(Number::from_f64(value).expect("the number is representable"))
}

fn object(text: &str) -> Json {
    serde_json::from_str(text).expect("the object parses")
}

fn attempt(text: &str) -> Result<ChatMcpRunner, McpLoopSetupError> {
    let entry: McpServerSettings =
        serde_json::from_str(text).map_err(|error| McpLoopSetupError::Invalid {
            server: "fake".to_owned(),
            feature: "server settings",
            value: error.to_string(),
        })?;
    let servers = BTreeMap::from([("fake".to_owned(), entry)]);
    ChatMcpRunner::new(
        servers,
        &transports(),
        fixed_clock,
        ApiLimits::default(),
        support::runtime_handle(),
    )
}

#[tokio::test]
async fn runner_loop_executes_the_tool_and_returns_the_follow_up() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), Some("configured")));
    let target = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![]),
    );
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("a completion arrives");
    };
    assert_eq!(content_of(&answer), "done");
    let calls = target.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|request| skipped(request, false)));
    assert!(request_has_text(&calls[1], "called search"));
    assert_eq!(
        server
            .methods()
            .iter()
            .filter(|method| *method == "tools/list")
            .count(),
        1
    );
    let calls_made: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|recorded| recorded.method.as_deref() == Some("tools/call"))
        .collect();
    assert_eq!(calls_made.len(), 1);
    assert_eq!(calls_made[0].tool.as_deref(), Some("search"));
    assert_eq!(calls_made[0].arguments, object(r#"{"q": "x"}"#));
}

#[tokio::test]
async fn runner_loop_serves_two_calls_in_a_row() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), Some("configured")));
    let first = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let second = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![]),
    );
    let CallOutcome::Response(first_answer) = runner.run(&call, &first, true).await.unwrap() else {
        panic!("a completion arrives");
    };
    let CallOutcome::Response(second_answer) = runner.run(&call, &second, true).await.unwrap()
    else {
        panic!("a completion arrives");
    };
    assert_eq!(content_of(&first_answer), "done");
    assert_eq!(content_of(&second_answer), "done");
    assert_eq!(
        server
            .methods()
            .iter()
            .filter(|method| *method == "tools/call")
            .count(),
        2
    );
}

#[tokio::test]
async fn runner_loop_serves_concurrent_calls() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), Some("configured")));
    let first = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let second = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![]),
    );
    let (left, right) = tokio::join!(
        runner.run(&call, &first, true),
        runner.run(&call, &second, true),
    );
    let CallOutcome::Response(left_answer) = left.unwrap() else {
        panic!("a completion arrives");
    };
    let CallOutcome::Response(right_answer) = right.unwrap() else {
        panic!("a completion arrives");
    };
    assert_eq!(content_of(&left_answer), "done");
    assert_eq!(content_of(&right_answer), "done");
    assert_eq!(
        server
            .methods()
            .iter()
            .filter(|method| *method == "tools/call")
            .count(),
        2
    );
}

#[tokio::test]
async fn runner_loop_sends_the_request_mcp_auth_header() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), Some("configured")));
    let target = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let secret_fields = object(r#"{"raw_headers": {"x-mcp-auth": "req-token"}}"#);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![("secret_fields", secret_fields)]),
    );
    drop(runner.run(&call, &target, true).await.unwrap());
    let recorded = server.requests();
    assert!(!recorded.is_empty());
    assert!(
        recorded
            .iter()
            .all(|request| request.authorization.as_deref() == Some("Bearer req-token"))
    );
}

#[tokio::test]
async fn runner_skip_marks_a_metadata_reply() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), None));
    let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
    let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("a completion arrives");
    };
    assert_eq!(content_of(&answer), "hi");
    let fields = provider_fields(&answer).expect("the metadata is attached");
    let Some(Json::List(listed)) = support::field(fields, "mcp_list_tools") else {
        panic!("the offered tools are recorded");
    };
    assert_eq!(listed.len(), 1);
    let function = support::field(&listed[0], "function").expect("the tool is an OpenAI function");
    assert_eq!(
        support::field(function, "name"),
        Some(&Json::Text("fake-search".to_owned()))
    );
    let calls = target.calls();
    assert_eq!(calls.len(), 1);
    assert!(skipped(&calls[0], false));
    assert!(server.methods().iter().any(|method| method == "tools/list"));
    assert!(!server.methods().iter().any(|method| method == "tools/call"));
}

#[tokio::test]
async fn runner_stream_follow_up_is_a_chat_stream() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), Some("configured")));
    let target = ScriptedTarget::new(vec![
        Ok(stream_reply(vec![
            stream_chunk(&stream_tool_calls("fake-search"), None),
            stream_chunk(&empty_delta(), Some("tool_calls")),
        ])),
        Ok(stream_reply(vec![stream_chunk(
            &stream_content("done"),
            Some("stop"),
        )])),
    ]);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        true,
        kwargs(vec![]),
    );
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::ChatStream(stream) = outcome else {
        panic!("a stream arrives");
    };
    let Json::List(chunks) = stream.model_response else {
        panic!("the stream carries chunks");
    };
    let encoded = serde_json::to_string(&chunks).expect("the chunks serialize");
    assert!(encoded.contains("mcp_list_tools"));
    assert!(encoded.contains("mcp_call_results"));
    assert!(encoded.contains("done"));
    let calls = target.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|request| skipped(request, true)));
    assert!(request_has_text(&calls[1], "called search"));
    assert_eq!(
        server
            .methods()
            .iter()
            .filter(|method| *method == "tools/call")
            .count(),
        1
    );
}

#[tokio::test]
async fn runner_stream_metadata_attaches_to_the_final_chunk() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), None));
    let target = ScriptedTarget::new(vec![Ok(stream_reply(vec![stream_chunk(
        &stream_content("hi"),
        Some("stop"),
    )]))]);
    let call = prepared(Some(vec![tool("fake", None)]), true, kwargs(vec![]));
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::ChatStream(stream) = outcome else {
        panic!("a stream arrives");
    };
    let Json::List(chunks) = stream.model_response else {
        panic!("the stream carries chunks");
    };
    let encoded = serde_json::to_string(&chunks).expect("the chunks serialize");
    assert!(encoded.contains("mcp_list_tools"));
    let final_chunk = chunks.last().expect("the stream has chunks");
    let Some(Json::List(choices)) = support::field(final_chunk, "choices") else {
        panic!("the final chunk carries choices");
    };
    let delta = support::field(&choices[0], "delta").expect("the choice carries a delta");
    let fields =
        support::field(delta, "provider_specific_fields").expect("the metadata is attached");
    assert!(support::field(fields, "mcp_list_tools").is_some());
}

#[tokio::test]
async fn runner_plain_call_without_mcp_tools() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), None));
    let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
    let call = prepared(None, false, kwargs(vec![]));
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("a completion arrives");
    };
    assert_eq!(content_of(&answer), "hi");
    let calls = target.calls();
    assert_eq!(calls.len(), 1);
    assert!(skipped(&calls[0], false));
    assert!(provider_fields(&answer).is_none());
    assert!(server.methods().is_empty());
}

#[tokio::test]
async fn runner_plain_keeps_request_parameters_and_prepared_kwargs() {
    let temperature = number(0.3);
    let prepared_top_p = number(0.9);
    let request_top_p = number(0.1);
    let request = kwargs(vec![
        ("model", Json::Text("other".to_owned())),
        ("messages", Json::List(Vec::new())),
        ("stream", Json::Bool(true)),
        ("temperature", temperature.clone()),
        ("top_p", request_top_p),
    ]);
    let call = prepared(None, false, kwargs(vec![("top_p", prepared_top_p.clone())]));
    let enriched = enrich_prepared(PreparedCompletion::McpLoop(call), &request);
    let PreparedCompletion::McpLoop(mcp_call) = enriched else {
        panic!("the MCP loop call survives");
    };
    assert!(mcp_call.stream);
    assert_eq!(mcp_call.kwargs.get("temperature"), Some(&temperature));
    assert_eq!(mcp_call.kwargs.get("top_p"), Some(&prepared_top_p));
    assert!(!mcp_call.kwargs.contains_key("model"));
    assert!(!mcp_call.kwargs.contains_key("messages"));
    assert!(!mcp_call.kwargs.contains_key("stream"));
}

#[tokio::test]
async fn runner_plain_leaves_other_calls_alone() {
    let request = kwargs(vec![("stream", Json::Bool(true))]);
    let call = prepared(None, false, kwargs(vec![]));
    let enriched = enrich_prepared(PreparedCompletion::Dispatch(call), &request);
    assert!(matches!(enriched, PreparedCompletion::Dispatch(_)));
}

#[tokio::test]
async fn runner_plain_denies_an_authenticated_unknown_server() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), None));
    let target = ScriptedTarget::new(vec![]);
    let auth = object(r#"{"api_key": "k"}"#);
    let call = prepared(
        Some(vec![tool("missing", None)]),
        false,
        kwargs(vec![("user_api_key_auth", auth)]),
    );
    let error = runner.run(&call, &target, true).await.unwrap_err();
    let CompletionCallError::Dispatch(DispatchError::Rejected {
        status,
        error_type,
        code,
        message,
        ..
    }) = error
    else {
        panic!("the denial is a rejected dispatch");
    };
    assert_eq!(status, 403);
    assert_eq!(error_type, "permission_error");
    assert_eq!(code, "403");
    assert!(message.contains("missing"));
}

#[tokio::test]
async fn runner_plain_unauthenticated_unknown_server_lists_nothing() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), None));
    let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
    let call = prepared(Some(vec![tool("missing", None)]), false, kwargs(vec![]));
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("a completion arrives");
    };
    assert_eq!(content_of(&answer), "hi");
    assert!(provider_fields(&answer).is_none());
    assert!(server.methods().is_empty());
}

#[tokio::test]
async fn runner_plain_allowed_tools_keep_their_names() {
    let server = RawMcpServer::start().await;
    let mut entry = settings(&server.url(), None);
    entry.allowed_tools = Some(vec!["search".to_owned()]);
    let runner = runner(entry);
    let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
    let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("a completion arrives");
    };
    let fields = provider_fields(&answer).expect("the metadata is attached");
    let Some(Json::List(listed)) = support::field(fields, "mcp_list_tools") else {
        panic!("the allowed tool is offered");
    };
    assert_eq!(listed.len(), 1);
}

#[tokio::test]
async fn runner_plain_disallowed_tools_are_dropped() {
    let server = RawMcpServer::start().await;
    let mut entry = settings(&server.url(), None);
    entry.disallowed_tools = Some(vec!["search".to_owned()]);
    let runner = runner(entry);
    let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
    let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("a completion arrives");
    };
    assert!(provider_fields(&answer).is_none());
}

#[tokio::test]
async fn runner_plain_matches_server_names_without_case() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), None));
    let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
    let call = prepared(Some(vec![tool("FAKE", None)]), false, kwargs(vec![]));
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("a completion arrives");
    };
    assert!(provider_fields(&answer).is_some());
}

#[tokio::test]
async fn runner_plain_reports_no_database() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    assert!(!McpToolListing::has_database(&service));
    assert!(!ToolsetCatalog::has_database(&service));
}

#[tokio::test]
async fn runner_plain_rejects_bad_server_settings() {
    assert!(matches!(
        attempt(r#"{"url": ""}"#),
        Err(McpLoopSetupError::MissingUrl { .. })
    ));
    assert!(matches!(
        attempt(r#"{"url": "http://127.0.0.1:1/mcp", "transport": "stdio"}"#),
        Err(McpLoopSetupError::Unsupported {
            feature: "transport",
            ..
        })
    ));
    assert!(matches!(
        attempt(r#"{"url": "http://127.0.0.1:1/mcp", "auth_type": "aws_sigv4"}"#),
        Err(McpLoopSetupError::Unsupported {
            feature: "auth_type",
            ..
        })
    ));
    assert!(matches!(
        attempt(r#"{"url": "http://127.0.0.1:1/mcp", "protocol_version": "1999-01-01"}"#),
        Err(McpLoopSetupError::Invalid {
            feature: "protocol_version",
            ..
        })
    ));
    assert!(matches!(
        attempt(r#"{"url": "http://127.0.0.1:1/mcp", "timeout": -1}"#),
        Err(McpLoopSetupError::Invalid {
            feature: "timeout",
            ..
        })
    ));
    drop(attempt(
        r#"{"url": "http://127.0.0.1:1/mcp", "transport": "sse", "timeout": 2.5, "protocol_version": "2025-06-18"}"#,
    )
    .expect("a reachable set of settings builds"));
}

#[tokio::test]
async fn runner_failure_tool_text_reaches_the_follow_up() {
    let server = RawMcpServer::refusing().await;
    let runner = runner(settings(&server.url(), None));
    let target = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![]),
    );
    let outcome = runner.run(&call, &target, true).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("a completion arrives");
    };
    assert_eq!(content_of(&answer), "done");
    let calls = target.calls();
    assert_eq!(calls.len(), 2);
    assert!(request_has_text(&calls[1], "the tool refused"));
}

#[tokio::test]
async fn runner_failure_model_call_is_a_litellm_error() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), None));
    let failure = CallError::from(plain_error("provider down"));
    let target = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Err(failure.clone()),
    ]);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![]),
    );
    let error = runner.run(&call, &target, true).await.unwrap_err();
    let CompletionCallError::Call(reported) = error else {
        panic!("the provider failure surfaces unchanged");
    };
    assert_eq!(reported, failure);
}

#[tokio::test]
async fn runner_plain_sends_the_server_auth_value() {
    let server = RawMcpServer::start().await;
    let runner = runner(settings(&server.url(), Some("configured")));
    let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
    let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
    drop(runner.run(&call, &target, true).await.unwrap());
    let recorded = server.requests();
    assert!(!recorded.is_empty());
    assert!(
        recorded
            .iter()
            .all(|request| request.authorization.as_deref() == Some("Bearer configured"))
    );
}

#[test]
fn runner_plain_reads_the_server_settings() {
    let default_entry = settings("http://127.0.0.1:1/mcp", None);
    let mut short_entry = settings("http://127.0.0.1:2/mcp", None);
    short_entry.timeout = Some(2.5_f64);
    let servers = resolve_servers(BTreeMap::from([
        ("default".to_owned(), default_entry),
        ("short".to_owned(), short_entry),
    ]))
    .expect("both servers resolve");
    assert_eq!(servers[0].timeout, Duration::from_secs(60));
    assert_eq!(
        servers[1].timeout,
        Duration::try_from_secs_f64(2.5).expect("2.5 seconds is a valid timeout")
    );
}

#[tokio::test]
async fn runner_plain_lists_registered_servers() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    let registered = McpServerRegistry::registered_servers(&service);
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0].fields.name, "fake");
    let names = ["fake".to_owned()];
    let request: AllowedServersRequest<'_, Json> = AllowedServersRequest {
        auth: None,
        permissions: None,
        servers: Some(&names),
    };
    let allowed = McpToolListing::allowed_servers(&service, &request)
        .await
        .expect("the allowed servers resolve");
    assert_eq!(allowed.len(), 1);
    assert_eq!(allowed[0].fields.name, "fake");
}

#[tokio::test]
async fn runner_plain_has_no_toolsets() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    let toolset = ToolsetCatalog::toolset_by_name_cached(&service, "ts")
        .await
        .expect("the catalog never fails");
    assert!(toolset.is_none());
    let permissions =
        ToolsetPermissionSource::resolve_toolset_permissions(&service, &["ts".to_owned()])
            .await
            .expect("the permission source never fails");
    assert!(permissions.is_empty());
}

#[tokio::test]
async fn runner_plain_resolves_server_names() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    let found = McpToolExecution::get_mcp_server_by_name(&service, "fake")
        .await
        .expect("the lookup never fails")
        .expect("the server is registered");
    assert_eq!(found.fields.name, "fake");
    let missing = McpToolExecution::get_mcp_server_by_name(&service, "other")
        .await
        .expect("the lookup never fails");
    assert!(missing.is_none());
    let from_tool = McpToolExecution::get_server_from_tool_name(&service, "fake-search")
        .await
        .expect("the lookup never fails")
        .expect("the tool name carries its server");
    assert_eq!(from_tool.fields.name, "fake");
    let unknown_tool = McpToolExecution::get_server_from_tool_name(&service, "other-search")
        .await
        .expect("the lookup never fails");
    assert!(unknown_tool.is_none());
    let display = McpToolExecution::resolve_display_name(&service, "fake-search", &found)
        .await
        .expect("the display name resolves");
    assert_eq!(display, "fake-search");
}

#[test]
fn runner_plain_stamps_logs_from_the_session_clock() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    let stamped = ExecutionLog::now(&service);
    let expected: DateTime<Utc> =
        DateTime::from_timestamp(fixed_clock(), 0).expect("the fixed clock is a valid timestamp");
    assert_eq!(stamped, expected);
    let call_id = ExecutionLog::new_call_id(&service);
    let parsed = Uuid::parse_str(&call_id).expect("the call id is a UUID");
    assert_eq!(parsed.to_string(), call_id);
}

#[test]
fn runner_plain_reads_text_tags() {
    assert_eq!(
        super::outcome::as_text(&Json::Text("tag".to_owned())),
        Some("tag")
    );
    assert_eq!(super::outcome::as_text(&Json::Bool(false)), None);
}

#[tokio::test]
async fn runner_plain_prefers_the_authentication_token() {
    let server = RawMcpServer::start().await;
    let mut entry = settings(&server.url(), Some("configured"));
    entry.authentication_token = Some(SecretString::from("token-secret"));
    let runner = runner(entry);
    let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
    let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
    drop(runner.run(&call, &target, true).await.unwrap());
    let recorded = server.requests();
    assert!(!recorded.is_empty());
    assert!(
        recorded
            .iter()
            .all(|request| request.authorization.as_deref() == Some("Bearer token-secret"))
    );
}

#[tokio::test]
async fn runner_plain_answers_to_the_config_key() {
    let mut entry = settings("http://127.0.0.1:1/mcp", None);
    entry.server_id = Some("pinned".to_owned());
    let servers =
        resolve_servers(BTreeMap::from([("fake".to_owned(), entry)])).expect("the server resolves");
    assert_eq!(
        servers[0].record.fields.server_name.as_deref(),
        Some("fake")
    );
    let per_server = BTreeMap::from([(
        "fake".to_owned(),
        BTreeMap::from([("authorization".to_owned(), SecretString::from("per-server"))]),
    )]);
    let chosen = server_auth_header(&servers[0].record, Some(&per_server), None);
    assert!(matches!(chosen, Some(ServerAuthHeader::PerServer(_))));
    let service = McpService::new(&transports(), servers, fixed_clock);
    let found = McpToolExecution::get_mcp_server_by_name(&service, "fake")
        .await
        .expect("the lookup never fails");
    assert!(found.is_some());
}

#[tokio::test]
async fn runner_loop_forwards_declared_extra_headers() {
    let server = RawMcpServer::start().await;
    let mut entry = settings(&server.url(), None);
    entry.extra_headers = Some(vec!["X-Tenant".to_owned()]);
    let runner = runner(entry);
    let target = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let secret_fields = object(r#"{"raw_headers": {"x-tenant": "acme", "x-other": "private"}}"#);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![("secret_fields", secret_fields)]),
    );
    let outcome = runner
        .run(&call, &target, true)
        .await
        .expect("the loop answers");
    drop(outcome);
    let recorded = server.requests();
    assert!(!recorded.is_empty());
    assert!(recorded.iter().all(|request| {
        request.headers.get("x-tenant").map(String::as_str) == Some("acme")
            && !request.headers.contains_key("x-other")
    }));
}

fn caller_headers_settings(url: &str, auth_type: AuthType) -> McpServerSettings {
    let mut entry = settings(url, None);
    entry.auth_type = Some(auth_type);
    entry.extra_headers = Some(vec!["Authorization".to_owned(), "X-Tenant".to_owned()]);
    entry
}

#[tokio::test]
async fn runner_loop_strips_the_caller_bearer_for_token_exchange() {
    let server = RawMcpServer::start().await;
    let runner = runner(caller_headers_settings(
        &server.url(),
        AuthType::Oauth2TokenExchange,
    ));
    let target = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let secret_fields =
        object(r#"{"raw_headers": {"authorization": "Bearer subject", "x-tenant": "acme"}}"#);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![("secret_fields", secret_fields)]),
    );
    drop(
        runner
            .run(&call, &target, true)
            .await
            .expect("the loop answers"),
    );
    let recorded = server.requests();
    assert!(!recorded.is_empty());
    assert!(recorded.iter().all(|request| {
        !request.headers.contains_key("authorization")
            && request.headers.get("x-tenant").map(String::as_str) == Some("acme")
    }));
}

#[tokio::test]
async fn runner_loop_strips_the_caller_bearer_for_oauth2() {
    let server = RawMcpServer::start().await;
    let runner = runner(caller_headers_settings(&server.url(), AuthType::Oauth2));
    let target = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let secret_fields =
        object(r#"{"raw_headers": {"authorization": "Bearer subject", "x-tenant": "acme"}}"#);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![("secret_fields", secret_fields)]),
    );
    drop(
        runner
            .run(&call, &target, true)
            .await
            .expect("the loop answers"),
    );
    let recorded = server.requests();
    assert!(!recorded.is_empty());
    assert!(recorded.iter().all(|request| {
        !request.headers.contains_key("authorization")
            && request.headers.get("x-tenant").map(String::as_str) == Some("acme")
    }));
}

#[tokio::test]
async fn runner_loop_forwards_the_caller_bearer_for_a_bearer_server() {
    let server = RawMcpServer::start().await;
    let runner = runner(caller_headers_settings(
        &server.url(),
        AuthType::BearerToken,
    ));
    let target = ScriptedTarget::new(vec![
        Ok(CallOutcome::Response(tool_call("fake-search"))),
        Ok(CallOutcome::Response(completion("done"))),
    ]);
    let secret_fields =
        object(r#"{"raw_headers": {"authorization": "Bearer subject", "x-tenant": "acme"}}"#);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![("secret_fields", secret_fields)]),
    );
    drop(
        runner
            .run(&call, &target, true)
            .await
            .expect("the loop answers"),
    );
    let recorded = server.requests();
    assert!(!recorded.is_empty());
    assert!(recorded.iter().all(|request| {
        request.authorization.as_deref() == Some("Bearer subject")
            && request.headers.get("x-tenant").map(String::as_str) == Some("acme")
    }));
}

#[test]
fn runner_plain_rejects_unknown_server_settings() {
    let error = serde_json::from_str::<McpServerSettings>(
        r#"{"url": "http://127.0.0.1:1/mcp", "allowed_params": {"search": ["q"]}}"#,
    )
    .expect_err("the unsupported setting is refused");
    assert!(error.to_string().contains("allowed_params"), "{error}");
}

#[rstest]
#[case::token("token-secret")]
#[case::header("header-secret")]
#[case::static_header("static-secret")]
fn runner_plain_redacts_credential_settings(#[case] secret: &str) {
    let entry: McpServerSettings = serde_json::from_str(
        r#"{"url": "http://127.0.0.1:1/mcp", "authentication_token": "token-secret", "auth_value": {"authorization": "header-secret"}, "static_headers": {"x-api-key": "static-secret"}}"#,
    )
    .expect("the settings parse");
    let rendered = format!("{entry:?}");
    assert!(
        !rendered.contains(secret),
        "the Debug output hides {secret}"
    );
}

#[tokio::test]
async fn runner_plain_keeps_the_loop_error_source() {
    let failure = ChatMcpError::Completion(ChatError::Timeout);
    let stream = stream::iter([Err::<StreamChunk, ChatMcpError>(failure)]).boxed();
    let error = outcome_of_loop(ChatMcpLoopResult::Stream(stream))
        .await
        .expect_err("the loop's failure surfaces");
    let CompletionCallError::McpLoop(typed) = error else {
        panic!("the loop failure keeps its typed source");
    };
    assert!(matches!(
        *typed,
        ChatMcpError::Completion(ChatError::Timeout)
    ));
}

#[test]
fn runner_plain_closes_its_sessions_when_it_drops() {
    let runner = runner(settings("http://127.0.0.1:1/mcp", None));
    let service = runner.service.clone();
    let client = service.session(&service.servers[0], None, None);
    assert!(!client.caller_cancelled.is_cancelled());
    assert!(!service.tracker.is_closed());
    drop(runner);
    assert!(client.caller_cancelled.is_cancelled());
    assert!(service.tracker.is_closed());
}

#[test]
fn runner_drop_waits_for_delayed_cleanup() {
    let runtime = Builder::new_multi_thread().enable_all().build().unwrap();
    let settings = BTreeMap::from([("fake".to_owned(), settings("http://127.0.0.1:1/mcp", None))]);
    let runner = ChatMcpRunner::new(
        settings,
        &transports(),
        fixed_clock,
        ApiLimits::default(),
        runtime.handle().clone(),
    )
    .expect("the runner builds");
    let finished = Arc::new(AtomicBool::new(false));
    let cleanup_finished = Arc::clone(&finished);
    let cleanup = {
        let _entered = runtime.enter();
        runner.service.tracker.spawn(async move {
            sleep(Duration::from_millis(30)).await;
            cleanup_finished.store(true, Ordering::SeqCst);
        })
    };
    drop(runner);
    assert!(cleanup.is_finished());
    assert!(finished.load(Ordering::SeqCst));
}

#[test]
fn runner_drop_waits_on_current_thread_runtime() {
    let worker_runtime = Builder::new_multi_thread().enable_all().build().unwrap();
    let caller_runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let settings = BTreeMap::from([("fake".to_owned(), settings("http://127.0.0.1:1/mcp", None))]);
    let runner = ChatMcpRunner::new(
        settings,
        &transports(),
        fixed_clock,
        ApiLimits::default(),
        worker_runtime.handle().clone(),
    )
    .expect("the runner builds");
    let finished = Arc::new(AtomicBool::new(false));
    let cleanup_finished = Arc::clone(&finished);
    let cleanup = {
        let _entered = worker_runtime.enter();
        runner.service.tracker.spawn(async move {
            sleep(Duration::from_millis(30)).await;
            cleanup_finished.store(true, Ordering::SeqCst);
        })
    };
    caller_runtime.block_on(async move { drop(runner) });
    assert!(cleanup.is_finished());
    assert!(finished.load(Ordering::SeqCst));
}

#[tokio::test]
async fn runner_plain_rejects_an_unrepresentable_clock() {
    let servers = BTreeMap::from([("fake".to_owned(), settings("http://127.0.0.1:1/mcp", None))]);
    let runner = ChatMcpRunner::new(
        servers,
        &transports(),
        || i64::MAX,
        ApiLimits::default(),
        support::runtime_handle(),
    )
    .expect("the runner builds");
    let target = ScriptedTarget::new(vec![]);
    let call = prepared(None, false, kwargs(vec![]));
    let error = runner
        .run(&call, &target, true)
        .await
        .expect_err("the clock value is refused");
    assert!(matches!(
        error,
        CompletionCallError::Clock { value } if value == i64::MAX
    ));
}
