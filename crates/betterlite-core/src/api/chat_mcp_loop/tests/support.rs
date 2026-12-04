#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::{McpTool, OpenAiTool, mcp_tool_to_openai};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use futures_util::{StreamExt as _, stream};
use serde_json::Number;

use crate::api::api_boundaries::ApiLimits;
use crate::api::chat_mcp_plans::records::InitialCall;
use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::responses_mcp_execute::ResponsesMcpExecute;
use crate::api::responses_mcp_execute::records::CallContext;
use crate::api::responses_parameters::mcp_headers::McpHeaders;

use super::super::ChatMcpLoop;
use super::super::error::ChatMcpError;
use super::super::records::{ChatMcpLoopInput, ChatMcpLoopResult, Completion, ExecutionContext};

#[derive(Clone, Copy)]
pub(super) enum ReplyMode {
    Normal,
    Completion,
    Other,
    Failure,
    Pending,
    StreamError,
    UsageStream,
}

pub(super) struct Fixture {
    pub(super) call: InitialCall,
    pub(super) calls: Mutex<Vec<InitialCall>>,
    pub(super) effects: Arc<Mutex<Vec<&'static str>>>,
    pub(super) reply: ReplyMode,
    pub(super) fail_tool: bool,
    pub(super) limits: ApiLimits,
    counter: CollectedCounter,
    map: BTreeMap<String, String>,
    headers: McpHeaders,
    context: CallContext,
    pub(super) tools: Vec<OpenAiTool>,
}

impl Fixture {
    pub(super) fn new(stream: bool) -> Self {
        Self {
            call: initial_call(stream),
            calls: Mutex::new(Vec::new()),
            effects: Arc::new(Mutex::new(Vec::new())),
            reply: ReplyMode::Normal,
            fail_tool: false,
            limits: ApiLimits::default(),
            counter: CollectedCounter::bundled().unwrap(),
            map: BTreeMap::from([("lookup".to_owned(), "server".to_owned())]),
            headers: McpHeaders {
                auth_header: None,
                server_auth_headers: None,
                oauth2_headers: None,
                raw_headers: None,
            },
            context: context(),
            tools: vec![mcp_tool_to_openai(&McpTool {
                name: "lookup".to_owned(),
                description: None,
                input_schema: Some(Object::new()),
                extra: Object::new(),
            })],
        }
    }

    pub(super) async fn run<'call>(
        &'call self,
        initial: ChatMcpLoopResult<'call>,
    ) -> Result<ChatMcpLoopResult<'call>, ChatMcpError> {
        let service = ChatMcpLoop {
            transport: self,
            executor: ResponsesMcpExecute {
                port: self,
                logging: self,
                settings: Settings::default(),
                limits: self.limits,
                prefixes: PrefixPolicy::default(),
                timeout: Duration::from_secs(5),
            },
            counter: &self.counter,
            clock: || 1,
            timeout: Duration::from_secs(5),
        };
        service
            .run(ChatMcpLoopInput {
                initial,
                follow_up: &self.call,
                openai_tools: &self.tools,
                execution: ExecutionContext {
                    tool_server_map: &self.map,
                    headers: &self.headers,
                    context: &self.context,
                },
            })
            .await
    }

    pub(super) fn initial_stream(&self) -> ChatMcpLoopResult<'static> {
        let mut chunks = [
            chunk(r#"{"role":"assistant","tool_calls":[{"index":0,"id":"call","type":"function","function":{"name":"lookup","arguments":"{}"}}]}"#, None),
            chunk("{}", Some("tool_calls")),
            chunk("{}", None),
        ].into_iter();
        let effects = Arc::clone(&self.effects);
        let source = stream::poll_fn(move |_context| {
            chunks.next().map_or_else(
                || {
                    effects.lock().unwrap().push("logged");
                    Poll::Ready(None)
                },
                |item| {
                    if chunks.as_slice().is_empty() {
                        effects.lock().unwrap().push("usage");
                    }
                    Poll::Ready(Some(Ok(item)))
                },
            )
        });
        ChatMcpLoopResult::Stream(source.boxed())
    }
}

fn context() -> CallContext {
    CallContext {
        auth: None,
        principal: PrincipalFacts::default(),
        call_id: Some("call-id".to_owned()),
        trace_id: Some("trace".to_owned()),
        tags: vec!["tag".to_owned()],
        guardrail_context: BTreeMap::new(),
        proxy_logging: false,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    }
}

fn initial_call(stream: bool) -> InitialCall {
    InitialCall {
        model: "gpt-4o-mini".to_owned(),
        messages: serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap(),
        tools: None,
        stream,
        skip_mcp_handler: false,
        mock_tool_calls: Some(Vec::new()),
        parameters: Object::from([("temperature".to_owned(), Json::Number(Number::from(0_u32)))]),
    }
}

pub(super) fn completion(calls: bool) -> ChatMcpLoopResult<'static> {
    let mut response: Completion = serde_json::from_str(r#"{"id":"initial","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":"thinking","tool_calls":[{"id":"call","type":"function","function":{"name":"lookup","arguments":"{}"}}],"provider_specific_fields":{"existing":"kept"}}}],"usage":{"prompt_tokens":8,"completion_tokens":3,"total_tokens":11}}"#).unwrap();
    if !calls {
        response.choices[0].message.tool_calls = None;
    }
    ChatMcpLoopResult::Completion(Box::new(response))
}

pub(super) fn chunk(delta: &str, finish: Option<&str>) -> StreamChunk {
    let reason = serde_json::to_string(&finish).unwrap();
    serde_json::from_str(&format!(r#"{{"id":"stream","created":1,"model":"gpt-4o-mini","choices":[{{"index":0,"delta":{delta},"finish_reason":{reason}}}]}}"#)).unwrap()
}
