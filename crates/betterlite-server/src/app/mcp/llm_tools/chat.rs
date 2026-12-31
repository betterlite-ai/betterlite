use super::{McpLlmTools, ServerState};
use crate::routes::chat::{PreparedChat, Stepped};
use crate::server::chat_setup::provider_call::control_options;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_loop::records::{
    ChatMcpLoopResult as Reply, Completion, CompletionTransport,
};
use betterlite_core::api::chat_mcp_plans::records::{
    CallMode, ChatMcpPlansInput, ChatMcpPlansResult as Plan, InitialCall,
};
use betterlite_core::api::responses_mcp_discovery::records::DiscoveryRequest;
use betterlite_core::api::responses_mcp_execute::records::CallContext;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer as Buffered, ChatFailure, ChatStreamAnswer,
};
use betterlite_http::{error::StreamReadError, proxy::transport_error::TransportError};
use betterlite_models::{controls::control_options::ControlOptions, decisions::Json};
use betterlite_openai::chat::{ChatRequest, deployment::ChatDeployment, execution::ChatError};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::stream::SseParser;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::{error::CompletionCallError, ports::McpLoopRunner};
use betterlite_sdk::completion_request::call::PreparedCall;
use betterlite_sdk::mcp_loop::{GatewayCaller, PortRunner, gateway_context};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use futures_util::stream::{iter, try_unfold};
use futures_util::{StreamExt as _, TryStreamExt as _};
use http::HeaderMap;
use indexmap::IndexMap;
use std::time::{Duration, Instant};
use std::{fmt::Display, io, sync::Arc};
type Runner = PortRunner<McpLlmTools<Json>>;
#[derive(Clone)]
pub(crate) struct ChatMcpCall {
    server: Arc<ServerState>,
    deployment: ChatDeployment,
    runner: Arc<Runner>,
    plan: Arc<Plan<Json>>,
    context: Arc<CallContext>,
    headers: Arc<ArcSwap<HeaderMap>>,
    request: ChatRequest,
    start: Instant,
}
pub(crate) fn failure<E>(error: E) -> ChatFailure
where
    E: Display,
{
    tracing::warn!(%error, "MCP chat request failed");
    ChatFailure::Internal {
        message: error.to_string(),
    }
}
type Answer<T> = Result<T, ChatFailure>;
pub(super) fn loop_failure(error: ChatMcpError) -> ChatFailure {
    match error {
        ChatMcpError::Completion(source) => ChatFailure::Route(source),
        ChatMcpError::Timeout(_) => ChatFailure::Route(ChatError::Timeout),
        ChatMcpError::Execute(_)
        | ChatMcpError::Followup(_)
        | ChatMcpError::Assembly(_)
        | ChatMcpError::Limit(_)
        | ChatMcpError::Record(_) => failure(error),
    }
}
fn plan_input(
    step: &Stepped,
    request: &ChatRequest,
    deployment: &ChatDeployment,
) -> Result<Option<ChatMcpPlansInput<Json>>, DispatchError> {
    let tools = request.tools.as_deref().unwrap_or_default();
    if !tools.iter().any(|tool| tool.kind == "mcp") {
        return Ok(None);
    }
    let invalid = |path: String| DispatchError::Rejected {
        status: 400,
        error_type: "invalid_request_error".to_owned(),
        message: format!("Invalid MCP field {path}"),
        param: Some(path),
        code: "400".to_owned(),
    };
    let configs = serde_path_to_error::deserialize(serde_json::to_value(tools).map_err(failure)?)
        .map_err(|error| invalid(format!("tools{}", error.path())))?;
    let mut discovery: DiscoveryRequest<Json> =
        serde_path_to_error::deserialize(JsonValue::Object(step.hooked.data.clone()))
            .map_err(|error| invalid(format!("request.{}", error.path())))?;
    control_options(request).map_err(ChatFailure::from)?;
    discovery.user_api_key_auth = Some(Json::Object(IndexMap::new()));
    Ok(Some(ChatMcpPlansInput {
        model: deployment.litellm_model.clone(),
        messages: request.messages.clone(),
        tools: Some(configs),
        stream: request.stream,
        request: discovery,
        permission_context: None,
        mock_tool_calls: None,
        parameters: IndexMap::new(),
    }))
}
impl McpLlmTools<Json> {
    async fn runner(mut self, timeout: Duration) -> Result<(Runner, GatewayCaller), DispatchError> {
        let area = (self.lookup_area)().map_err(failure)?;
        self.snapshot(&area).await;
        let caller = GatewayCaller {
            key: self.key.as_deref().cloned(),
            key_header: self.scan.custom_key_header_name.clone(),
            credentials: self.scan.upstream_credential_names.clone(),
        };
        let settings = self.settings.clone();
        let execution = self.execution;
        let runtime = area.chat.as_ref().map_err(failure)?;
        let runner = runtime.with_ports(self, settings, execution, timeout);
        Ok((runner, caller))
    }
}
pub(crate) struct AttemptRunner<'call>(pub(crate) &'call McpLlmTools<Json>, pub(crate) Duration);
type Outcome = Result<CallOutcome, CompletionCallError>;
#[async_trait]
impl McpLoopRunner for AttemptRunner<'_> {
    async fn run(&self, call: &PreparedCall, target: &dyn CallTarget, _: bool) -> Outcome {
        let Self(tools, timeout) = *self;
        let (runner, caller) = tools.clone().runner(timeout).await?;
        Box::pin(runner.execute(call, target, Some(caller))).await
    }
}
impl ChatMcpCall {
    pub(crate) async fn select(
        chat: &PreparedChat,
        deployment: &ChatDeployment,
        ordinary: &Arc<dyn ChatCall>,
    ) -> Result<Arc<dyn ChatCall>, CompletionCallError> {
        let Some(step) = &chat.stepped else {
            return Ok(Arc::clone(ordinary));
        };
        let Some(input) = plan_input(step, &chat.request, deployment)? else {
            return Ok(Arc::clone(ordinary));
        };
        let mut ports = McpLlmTools::from_state(&step.server);
        ports.key = Some(Arc::new(step.hooked.hooks.key.clone()));
        let start = Instant::now();
        let (runner, caller) = ports.runner(deployment.timeout).await?;
        let plan = runner.plan(&input).await?;
        if plan.mode == CallMode::Direct {
            return Ok(Arc::clone(ordinary));
        }
        Ok(Arc::new(Self {
            server: Arc::clone(&step.server),
            deployment: deployment.clone(),
            runner: Arc::new(runner),
            context: Arc::new(gateway_context(&plan, caller)?),
            plan: Arc::new(plan),
            headers: Arc::default(),
            start,
            request: chat.request.clone(),
        }))
    }
    async fn initial(&self) -> Answer<Reply<'static>> {
        CompletionTransport::complete(self, &self.plan.initial)
            .await
            .map_err(loop_failure)
    }
}
#[async_trait]
impl CompletionTransport for ChatMcpCall {
    async fn complete(&self, call: &InitialCall) -> Result<Reply<'static>, ChatMcpError> {
        let mut request = self.request.clone();
        request.messages.clone_from(&call.messages);
        request.tools = serde_json::from_value(serde_json::to_value(&call.tools)?)?;
        request.passthrough.shift_remove("_skip_mcp_handler");
        let executor = &self.server.executor;
        if !call.stream {
            let result = executor.send(&self.deployment, &request).await?;
            self.headers.store(Arc::new(result.upstream.headers));
            let body = serde_json::to_value(result.response)?;
            return Ok(Reply::Completion(serde_json::from_value(body)?));
        }
        let response = executor.stream(&self.deployment, &request).await?;
        let headers = response.response.headers().clone();
        self.headers.store(Arc::new(headers));
        let batches = async_stream::stream! {
            let _lease = response.lease;
            let mut chunks = response.response.bytes_stream();
            let mut parser = SseParser::default();
            while let Some(chunk) = chunks.next().await {
                yield chunk
                    .map_err(|source| ChatError::Http { source: TransportError::sending(source) })
                    .and_then(|bytes| parser.push(&bytes).map_err(|error| {
                        tracing::warn!(%error, "MCP provider SSE decode failed");
                        ChatError::TooLarge
                    }))
                    .map_err(ChatMcpError::from);
            }
            yield Ok(parser.finish());
        };
        let events = batches.map_ok(|batch| iter(batch.into_iter().map(Ok::<_, ChatMcpError>)));
        let stream = try_unfold(events.try_flatten().boxed(), |mut frames| async move {
            let batch = frames.try_next().await?;
            let payload = batch.as_deref().filter(|data| *data != b"[DONE]");
            let decoded = payload.map(serde_json::from_slice).transpose()?;
            Ok(decoded.map(|chunk| (chunk, frames)))
        });
        Ok(Reply::Stream(stream.boxed()))
    }
}
fn add_listing(plan: &Plan<Json>, response: &mut Completion) -> Answer<()> {
    if plan.follow_up.is_some() || plan.openai_tools.is_empty() {
        return Ok(());
    }
    let tools = serde_json::to_value(&plan.openai_tools).map_err(failure)?;
    for choice in &mut response.choices {
        let extra = &mut choice.message.passthrough;
        let fields = extra.entry("provider_specific_fields".to_owned());
        let current = fields.or_insert_with(|| JsonValue::Object(JsonMap::new()));
        if let JsonValue::Object(map) = current {
            map.insert("mcp_list_tools".to_owned(), tools.clone());
        }
    }
    Ok(())
}
#[async_trait]
impl ChatCall for ChatMcpCall {
    fn prepare(&self, request: &ChatRequest) -> Answer<ControlOptions> {
        control_options(request).map_err(ChatFailure::from)
    }
    async fn complete(&self, _: ChatCallInput<'_>, _: ControlOptions) -> Answer<Buffered> {
        let reply = self.initial().await?;
        let result = self.runner.run_loop(&self.plan, reply, self, &self.context);
        match result.await {
            Ok(Reply::Completion(mut response)) => {
                add_listing(&self.plan, &mut response)?;
                Ok(Buffered {
                    body: serde_json::to_vec(&response).map_err(failure)?,
                    upstream_time: self.start.elapsed(),
                    upstream_headers: self.headers.load().as_ref().clone(),
                })
            }
            Ok(Reply::Stream(_) | Reply::Other(_)) => Err(ChatFailure::Mismatched),
            Err(CompletionCallError::McpLoop(source)) => Err(loop_failure(*source)),
            Err(error) => Err(failure(error)),
        }
    }
    async fn stream(&self, _: ChatCallInput<'_>, _: ControlOptions) -> Answer<ChatStreamAnswer> {
        let first = self.initial().await?;
        let transport = self.clone();
        let upstream_headers = self.headers.load().as_ref().clone();
        let upstream_time = self.start.elapsed();
        let body = async_stream::stream! {
            let plan = &transport.plan;
            let reply = match transport.runner.run_loop(plan, first, &transport, &transport.context).await {
                Ok(answer) => answer,
                Err(CompletionCallError::McpLoop(source)) => { yield Err(StreamReadError::from(*source)); return; }
                Err(error) => { yield Err(StreamReadError::Local(io::Error::other(error))); return; }
            };
            if let Reply::Stream(mut chunks) = reply {
                while let Some(item) = chunks.next().await {
                    match item.and_then(|chunk| encode_chunk(plan, chunk)) {
                        Ok(bytes) => yield Ok(bytes),
                        Err(error) => { yield Err(StreamReadError::from(error)); return; }
                    }
                }
            }
            yield Ok(b"data: [DONE]\n\n".to_vec());
        };
        Ok(ChatStreamAnswer {
            body: body.boxed(),
            upstream_headers,
            upstream_time,
        })
    }
}
fn encode_chunk(plan: &Plan<Json>, mut chunk: StreamChunk) -> Result<Vec<u8>, ChatMcpError> {
    if plan.follow_up.is_none() && !plan.openai_tools.is_empty() {
        let choices = chunk.choices.iter_mut();
        for choice in choices.filter(|choice| choice.finish_reason.is_some()) {
            let tools = serde_json::from_value(serde_json::to_value(&plan.openai_tools)?)?;
            let metadata = &mut choice.delta.provider_specific_fields;
            let extra = metadata.get_or_insert_default();
            extra.insert("mcp_list_tools".to_owned(), tools);
        }
    }
    let mut fields: JsonMap = serde_json::from_value(serde_json::to_value(chunk)?)?;
    fields.retain(|name, value| {
        name != "hidden_params" && (name != "provider_specific_fields" || !value.is_null())
    });
    let json = serde_json::to_string(&fields)?;
    Ok(format!("data: {json}\n\n").into_bytes())
}

mod tests;
