use std::collections::VecDeque;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::support::{ScriptedOpener, files, json};
use crate::api::messages_dispatch::records::MessagesDispatchInput;
use crate::api::messages_native_call::records::{
    CallSettings, McpExpansionCall, MessagesForwardCall, MessagesNativeCallResult,
};
use crate::api::messages_native_execute::entry::{MessagesEntryResult, MessagesExecuteStream};
use crate::api::messages_native_execute::error::MessagesExecuteError;
use crate::api::messages_options::mock::mock_message;
use crate::api::skills::continuation::messages::{ContinuationRequest, MessagesContinuation as _};
use crate::api::skills::hook::execution::{SandboxFile, SkillsSandbox};
use crate::api::skills::hook::response::HookResponse;
use crate::api::skills::hook::settings::HookSettings;
use crate::api::skills::wiring::messages::{
    MessagesAdapterError, MessagesDispatchContinuation, MessagesDispatchService,
};
use crate::api::skills::wiring::sandbox::sandbox_executor;
use crate::skills::sandbox::session::RunResult;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct DispatchFailure {
    message: &'static str,
}

struct ScriptedDispatch {
    replies: Mutex<VecDeque<Result<MessagesNativeCallResult, DispatchFailure>>>,
    inputs: Mutex<Vec<MessagesDispatchInput>>,
}

impl ScriptedDispatch {
    fn new(replies: Vec<Result<MessagesNativeCallResult, DispatchFailure>>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            inputs: Mutex::new(Vec::new()),
        }
    }

    fn inputs(&self) -> Vec<MessagesDispatchInput> {
        self.inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl MessagesDispatchService for ScriptedDispatch {
    type Error = DispatchFailure;

    fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> impl Future<Output = Result<MessagesNativeCallResult, DispatchFailure>> + Send {
        self.inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(input);
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .expect("the test scripted a reply for every dispatch");
        ready(reply)
    }
}

struct NoChunks;

#[async_trait]
impl MessagesExecuteStream for NoChunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        Ok(None)
    }
}

fn request() -> ContinuationRequest {
    ContinuationRequest {
        model: "claude-sonnet".to_owned(),
        messages: vec![json(r#"{"role":"user","content":"hi"}"#)],
        tools: vec![json(r#"{"name":"litellm_code_execution"}"#)],
        max_tokens: 1_234,
    }
}

fn body(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn forward_call() -> MessagesForwardCall {
    MessagesForwardCall {
        model: "claude-sonnet".to_owned(),
        max_tokens: 1_234,
        messages: Vec::new(),
        metadata: None,
        stop_sequences: None,
        stream: false,
        system: None,
        temperature: None,
        thinking: None,
        tool_choice: None,
        tools: None,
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

fn continuation_with(
    outcome: MessagesNativeCallResult,
) -> MessagesDispatchContinuation<ScriptedDispatch> {
    MessagesDispatchContinuation {
        dispatch: ScriptedDispatch::new(vec![Ok(outcome)]),
    }
}

const fn sandbox_settings() -> HookSettings {
    HookSettings {
        max_iterations: 10,
        sandbox_timeout: Duration::from_secs(7),
    }
}

fn sandbox_runs() -> Vec<RunResult> {
    vec![
        RunResult {
            exit_code: 0,
            stdout: Some("printed".to_owned()),
            stderr: Some(String::new()),
        },
        RunResult {
            exit_code: 0,
            stdout: Some(r#"["/sandbox/out.png"]"#.to_owned()),
            stderr: None,
        },
    ]
}

#[tokio::test]
async fn adapters_messages_forward_exactly_model_messages_tools_and_max_tokens() {
    let continuation = continuation_with(MessagesNativeCallResult::Native(Box::new(
        MessagesEntryResult::None,
    )));
    let outcome = continuation.create(&request()).await.unwrap();
    assert_eq!(outcome, None);
    let inputs = continuation.dispatch.inputs();
    assert_eq!(inputs.len(), 1);
    let input = &inputs[0];
    let forwarded = input.request.as_ref().unwrap();
    assert_eq!(forwarded.model, "claude-sonnet");
    assert_eq!(
        forwarded.messages,
        vec![body(r#"{"role":"user","content":"hi"}"#)]
    );
    assert_eq!(
        forwarded.tools,
        Some(vec![body(r#"{"name":"litellm_code_execution"}"#)])
    );
    assert_eq!(forwarded.max_tokens, Some(1_234));
    assert_eq!(input.settings, CallSettings::default());
    assert!(input.forwarded.is_empty());
}

#[tokio::test]
async fn adapters_messages_returns_a_response_body_as_a_dict() {
    let continuation = continuation_with(MessagesNativeCallResult::Native(Box::new(
        MessagesEntryResult::Response(body(
            r#"{"id":"msg_1","content":[],"stop_reason":"end_turn"}"#,
        )),
    )));
    let outcome = continuation.create(&request()).await.unwrap();
    let Some(HookResponse::Dict(fields)) = outcome else {
        panic!("the adapter returns the body as a dict");
    };
    assert_eq!(fields["id"], json(r#""msg_1""#));
    assert_eq!(fields["stop_reason"], json(r#""end_turn""#));
}

#[tokio::test]
async fn adapters_messages_returns_a_mock_response_as_a_dict() {
    let mock = mock_message("claude-sonnet", Some("hello")).unwrap();
    let continuation = continuation_with(MessagesNativeCallResult::Mock(Box::new(mock)));
    let outcome = continuation.create(&request()).await.unwrap();
    let Some(HookResponse::Dict(fields)) = outcome else {
        panic!("the adapter returns the body as a dict");
    };
    assert_eq!(fields["id"], json(r#""msg_013Zva2CMHLNnXjNJJKqJ2EF""#));
    assert_eq!(fields["content"][0]["text"], json(r#""hello""#));
    assert_eq!(fields["type"], json(r#""message""#));
}

#[tokio::test]
async fn adapters_messages_rejects_a_streamed_result() {
    let continuation = continuation_with(MessagesNativeCallResult::Native(Box::new(
        MessagesEntryResult::Stream(Box::new(NoChunks)),
    )));
    let result = continuation.create(&request()).await;
    assert!(matches!(result, Err(MessagesAdapterError::Stream)));
}

#[tokio::test]
async fn adapters_messages_rejects_an_outcome_that_never_ran_the_call() {
    let chat = continuation_with(MessagesNativeCallResult::Chat(Box::new(forward_call())))
        .create(&request())
        .await;
    assert!(matches!(chat, Err(MessagesAdapterError::Unrouted)));
    let responses = continuation_with(MessagesNativeCallResult::Responses(
        Box::new(forward_call()),
    ))
    .create(&request())
    .await;
    assert!(matches!(responses, Err(MessagesAdapterError::Unrouted)));
    let mcp = continuation_with(MessagesNativeCallResult::Mcp(Box::new(McpExpansionCall {
        call: forward_call(),
        container: None,
    })))
    .create(&request())
    .await;
    assert!(matches!(mcp, Err(MessagesAdapterError::Unrouted)));
}

#[tokio::test]
async fn adapters_messages_reports_a_dispatch_failure() {
    let continuation = MessagesDispatchContinuation {
        dispatch: ScriptedDispatch::new(vec![Err(DispatchFailure { message: "boom" })]),
    };
    let result = continuation.create(&request()).await;
    assert!(matches!(
        result,
        Err(MessagesAdapterError::Dispatch(DispatchFailure {
            message: "boom"
        }))
    ));
}

#[tokio::test]
async fn adapters_messages_rejects_max_tokens_past_i64() {
    let continuation = MessagesDispatchContinuation {
        dispatch: ScriptedDispatch::new(Vec::new()),
    };
    let mut large = request();
    large.max_tokens = u64::MAX;
    let result = continuation.create(&large).await;
    assert!(matches!(
        result,
        Err(MessagesAdapterError::MaxTokens(value)) if value == u64::MAX
    ));
    assert!(continuation.dispatch.inputs().is_empty());
}

#[tokio::test]
async fn adapters_sandbox_maps_the_executor_result() {
    let opener = ScriptedOpener::new(sandbox_runs());
    let copies = Arc::clone(&opener.copies);
    let adapter = sandbox_executor(&sandbox_settings(), opener);
    assert_eq!(adapter.executor.image, None);
    assert_eq!(adapter.executor.timeout, Duration::from_secs(7));
    let outcome =
        SkillsSandbox::execute(&adapter, "print(1)", &files(&[("core/run.py", "print(1)")]))
            .await
            .unwrap();
    assert_eq!(outcome.output, Some("printed".to_owned()));
    assert_eq!(outcome.error, Some(String::new()));
    assert_eq!(
        outcome.files,
        vec![SandboxFile {
            name: "out.png".to_owned(),
            mime_type: "image/png".to_owned(),
            content_base64: STANDARD.encode("bytes of /sandbox/out.png"),
        }]
    );
    let staged = copies
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].1, "/sandbox/core/run.py");
    assert!(staged[0].0.ends_with("core/run.py"));
}
