mod ports;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::chat_mcp_loop::ChatMcpLoop;
use betterlite_core::api::chat_mcp_loop::records::{
    ChatMcpLoopInput, ChatMcpLoopResult, Completion, ExecutionContext,
};
use betterlite_core::api::chat_mcp_plans::records::{InitialCall, PlannedTool};
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::responses_mcp_execute::ResponsesMcpExecute;
use betterlite_core::api::responses_mcp_execute::records::CallContext;
use betterlite_core::api::responses_parameters::mcp_headers::McpHeaders;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::{McpTool, OpenAiTool, mcp_tool_to_openai};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_prompts::arguments::json::Object;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_chunk_shaping::records::{JsonObject, StreamChunk};
use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;
use tracing::subscriber::with_default;

use self::ports::{Captured, Script, initial_stream};

#[derive(Deserialize)]
pub(crate) struct Input {
    stream: bool,
    followup_stream: bool,
    initial: Completion,
    followup: Completion,
    chunks: Vec<StreamChunk>,
    followup_chunks: Vec<StreamChunk>,
    tool_response: CallToolResult,
}

#[derive(Deserialize, Serialize)]
struct MessageView {
    content: Option<String>,
    #[serde(default)]
    provider_specific_fields: JsonObject,
}

#[derive(Serialize)]
struct Answer {
    messages: Vec<MessageView>,
    requests: Vec<InitialCall>,
    effects: Vec<String>,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Deserialize, Serialize)]
struct Diagnostic {
    level: String,
    fields: LogFields,
}
#[derive(Deserialize, Serialize)]
struct LogFields {
    message: String,
}

pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let captured = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .without_time()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(Captured(Arc::clone(&captured)))
            .finish();
        let mut answer = with_default(subscriber, || runtime.block_on(execute(input)))?;
        let bytes = captured.lock().or_value_error()?;
        for line in bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let record: Diagnostic = serde_json::from_slice(line).or_value_error()?;
            if record.fields.message.starts_with("Follow-up") {
                answer.diagnostics.push(record);
            }
        }
        drop(bytes);
        serde_json::to_value(answer).or_value_error()
    }
}

async fn execute(input: &Input) -> Result<Answer, Box<HelperError>> {
    let script = Script {
        input,
        effects: Arc::new(Mutex::new(Vec::new())),
        requests: Mutex::new(Vec::new()),
    };
    let tools = vec![mcp_tool_to_openai(&McpTool {
        name: "lookup".to_owned(),
        description: None,
        input_schema: Some(Object::new()),
        extra: Object::new(),
    })];
    let call = InitialCall {
        model: "gpt-4o-mini".to_owned(),
        messages: serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).or_value_error()?,
        tools: Some(tools.iter().cloned().map(PlannedTool::Discovered).collect()),
        stream: input.stream,
        skip_mcp_handler: true,
        mock_tool_calls: None,
        parameters: Object::new(),
    };
    let counter = CollectedCounter::bundled()
        .ok_or("bundled counter missing")
        .or_value_error()?;
    let headers = McpHeaders {
        auth_header: None,
        server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: None,
    };
    let messages = run(&script, &call, &tools, &counter, &headers).await?;
    Ok(Answer {
        messages,
        requests: script.requests.into_inner().or_value_error()?,
        effects: script.effects.lock().or_value_error()?.clone(),
        diagnostics: Vec::new(),
    })
}

async fn run(
    script: &Script<'_>,
    call: &InitialCall,
    tools: &[OpenAiTool],
    counter: &CollectedCounter,
    headers: &McpHeaders,
) -> Result<Vec<MessageView>, Box<HelperError>> {
    let context = CallContext {
        auth: None,
        principal: PrincipalFacts::default(),
        call_id: None,
        trace_id: None,
        tags: Vec::new(),
        guardrail_context: BTreeMap::new(),
        proxy_logging: false,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    };
    let service = ChatMcpLoop {
        transport: script,
        executor: ResponsesMcpExecute {
            port: script,
            logging: script,
            settings: Settings::default(),
            limits: ApiLimits::default(),
            prefixes: PrefixPolicy::default(),
            timeout: Duration::from_secs(5),
        },
        counter,
        clock: || 1,
        timeout: Duration::from_secs(5),
    };
    let map = BTreeMap::from([("lookup".to_owned(), String::new())]);
    let execution = ExecutionContext {
        tool_server_map: &map,
        headers,
        context: &context,
    };
    let input = loop_input(script, call, tools, execution);
    let reply = service.run(input).await.or_value_error()?;
    views(reply).await
}

fn loop_input<'call>(
    script: &Script<'_>,
    call: &'call InitialCall,
    tools: &'call [OpenAiTool],
    execution: ExecutionContext<'call>,
) -> ChatMcpLoopInput<'call> {
    let initial = if script.input.stream {
        initial_stream(script)
    } else {
        ChatMcpLoopResult::Completion(Box::new(script.input.initial.clone()))
    };
    ChatMcpLoopInput {
        initial,
        follow_up: call,
        openai_tools: tools,
        execution,
    }
}

async fn views(reply: ChatMcpLoopResult<'_>) -> Result<Vec<MessageView>, Box<HelperError>> {
    let mut messages = Vec::new();
    match reply {
        ChatMcpLoopResult::Completion(response) => {
            for choice in response.choices {
                messages.push(
                    serde_json::from_value(serde_json::to_value(choice.message).or_value_error()?)
                        .or_value_error()?,
                );
            }
        }
        ChatMcpLoopResult::Stream(mut stream) => {
            while let Some(item) = stream.next().await {
                for choice in item.or_value_error()?.choices {
                    messages.push(MessageView {
                        content: choice.delta.content,
                        provider_specific_fields: choice
                            .delta
                            .provider_specific_fields
                            .unwrap_or_default(),
                    });
                }
            }
        }
        ChatMcpLoopResult::Other(_) => {}
    }
    for message in &mut messages {
        message.provider_specific_fields.remove("mcp_list_tools");
    }
    Ok(messages)
}
