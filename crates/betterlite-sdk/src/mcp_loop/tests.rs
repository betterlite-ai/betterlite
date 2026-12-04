#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::error::Error as _;
use std::future::pending;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
use futures_util::future::{Either, select};
use futures_util::stream;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use tokio::runtime::{Builder, Handle};
use tokio::sync::{Notify, mpsc};
use tokio::task::{JoinError, yield_now};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::{CallError, plain_error};
use crate::call_wrapper::target::CallTarget as _;
use crate::completion_call::error::CompletionCallError;
use crate::completion_call::ports::McpLoopRunner as _;
use crate::completion_request::call::PreparedCompletion;
use crate::mcp_loop::convert::{AuthType, McpServerSettings, resolve_servers};
use crate::mcp_loop::enrich_prepared;
use crate::mcp_loop::error::McpLoopSetupError;
use crate::mcp_loop::outcome::outcome_of_loop;
use crate::mcp_loop::runner::ChatMcpRunner;
use crate::mcp_loop::service::McpService;
use crate::mcp_loop::transport::{TargetProxy, TargetRequest, drive_target_task};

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

fn assert_method_count(server: &RawMcpServer, method: &str, expected: usize) {
    assert_eq!(
        server
            .methods()
            .iter()
            .filter(|recorded| recorded.as_str() == method)
            .count(),
        expected,
        "unexpected MCP request count for {method}"
    );
}

fn attempt(runtime: &Handle, text: &str) -> Result<ChatMcpRunner, McpLoopSetupError> {
    let entry: McpServerSettings =
        serde_json::from_str(text).map_err(|error| McpLoopSetupError::Invalid {
            server: "fake".to_owned(),
            feature: "server settings",
            value: error.to_string(),
        })?;
    ChatMcpRunner::new(
        BTreeMap::from([("fake".to_owned(), entry)]),
        &transports(),
        fixed_clock,
        ApiLimits::default(),
        runtime.clone(),
    )
}

include!("tests/runner_calls.rs");
include!("tests/runner_service.rs");

#[tokio::test]
async fn runner_loop_proxy_routes_retry_to_target() {
    let (sender, mut receiver) = mpsc::channel::<TargetRequest>(1);
    let proxy = TargetProxy { requests: sender };
    assert_eq!(proxy.name(), "mcp-loop-proxy");
    let request = kwargs(vec![("marker", Json::Bool(true))]);
    let (outcome, ()) = tokio::join!(proxy.retry(request.clone(), None), async {
        let (forwarded, response) = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("the proxy forwards its request")
            .expect("the request sender remains alive");
        assert_eq!(forwarded, request);
        let _send_error = response.send(Ok(CallOutcome::Response(completion("proxied"))));
    },);
    let CallOutcome::Response(answer) = outcome.expect("the target reply returns through retry")
    else {
        panic!("the proxy returns the target completion");
    };
    assert_eq!(content_of(&answer), "proxied");
}

#[tokio::test]
async fn runner_failure_worker_ends_pending_model_call() {
    let target = ScriptedTarget::new(vec![]);
    let started = CancellationToken::new();
    let dropped = CancellationToken::new();
    target.queue_pending(started.clone(), dropped.clone());
    let (sender, receiver) = mpsc::channel(1);
    let proxy = TargetProxy { requests: sender };
    let tracker = TaskTracker::new();
    let worker = tracker.spawn(async move {
        if let Either::Right((result, _)) = select(
            pin!(started.cancelled()),
            proxy.call(RequestMap::default(), None),
        )
        .await
        {
            panic!("the model is pending: {result:?}");
        }
        Err(CompletionCallError::McpLoop(Box::new(
            ChatMcpError::Completion(ChatError::Timeout),
        )))
    });
    let error = timeout(
        Duration::from_secs(1),
        drive_target_task(worker, receiver, &target),
    )
    .await
    .expect("worker completion cancels the stalled model call")
    .unwrap_err();
    assert!(matches!(error, CompletionCallError::McpLoop(_)));
    assert!(dropped.is_cancelled());
    tracker.close();
    tracker.wait().await;
}

#[rstest]
#[case::cancelled(false)]
#[case::panicked(true)]
#[tokio::test]
async fn runner_failure_preserves_join_source(#[case] panicked: bool) {
    let tracker = TaskTracker::new();
    let worker = tracker.spawn(async move {
        assert!(!panicked, "the worker panicked");
        pending::<Result<CallOutcome, CompletionCallError>>().await
    });
    if !panicked {
        worker.abort();
    }
    let (sender, receiver) = mpsc::channel(1);
    drop(sender);
    let target = ScriptedTarget::new(vec![]);
    let error = drive_target_task(worker, receiver, &target)
        .await
        .unwrap_err();
    let CompletionCallError::McpTask { source } = &error else {
        panic!("the worker join error remains typed");
    };
    assert_eq!(source.is_panic(), panicked);
    assert_eq!(source.is_cancelled(), !panicked);
    assert!(error.source().unwrap().is::<JoinError>());
    tracker.close();
    tracker.wait().await;
}
