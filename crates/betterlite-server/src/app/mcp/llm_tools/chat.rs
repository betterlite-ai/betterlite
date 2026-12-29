use super::McpLlmTools;
use crate::routes::chat::{PreparedChat, Stepped};
use crate::server::chat_setup::provider_call::control_options;
use crate::state::ServerState;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use betterlite_core::api::responses_mcp_execute::records::CallContext;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::{
    api::{
        chat_mcp_loop::{
            error::ChatMcpError,
            records::{ChatMcpLoopResult as Reply, Completion, CompletionTransport},
        },
        chat_mcp_plans::records::{CallMode, ChatMcpPlansInput, ChatMcpPlansResult, InitialCall},
    },
    operation::chat::{
        ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatStreamAnswer,
    },
};
use betterlite_http::{error::HttpError, proxy::transport_error::TransportError};
use betterlite_models::{controls::control_options::ControlOptions, decisions::Json};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::{
    chat::{ChatRequest, deployment::ChatDeployment, execution::ChatError},
    stream::SseParser,
};
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::{error::CompletionCallError, ports::McpLoopRunner};
use betterlite_sdk::completion_request::call::PreparedCall;
use betterlite_sdk::mcp_loop::{GatewayCaller, PortRunner, gateway_context, runner::ChatMcpRunner};
use futures_util::StreamExt as _;
use http::HeaderMap;
use indexmap::IndexMap;
use std::time::{Duration, Instant};
use std::{fmt::Display, sync::Arc};

#[derive(Clone)]
pub(crate) struct ChatMcpCall {
    server: Arc<ServerState>,
    deployment: ChatDeployment,
    runner: PortRunner<McpLlmTools<Json>>,
    plan: Arc<ChatMcpPlansResult<Json>>,
    context: Arc<CallContext>,
    headers: Arc<ArcSwap<HeaderMap>>,
    request: ChatRequest,
    start: Instant,
}
fn failure<E: Display>(error: E) -> ChatFailure {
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
        other => failure(other),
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
    let mut input: ChatMcpPlansInput<Json> = serde_path_to_error::deserialize(serde_json::json!({
        "model":deployment.litellm_model,"messages":request.messages,
        "tools":tools,"stream":request.stream,"request":step.hooked.data
    }))
    .map_err(|error| DispatchError::Rejected {
        status: 400,
        error_type: "invalid_request_error".to_owned(),
        param: Some(error.path().to_string()),
        code: "400".to_owned(),
        message: format!("Invalid MCP field {}", error.path()),
    })?;
    control_options(request).map_err(ChatFailure::from)?;
    input.request.user_api_key_auth = Some(Json::Object(IndexMap::new()));
    Ok(Some(input))
}
impl McpLlmTools<Json> {
    fn plan_failure(&self, error: CompletionCallError) -> DispatchError {
        match self.denied.get() {
            Some(detail) => DispatchError::Rejected {
                status: 403,
                error_type: "permission_error".to_owned(),
                param: None,
                code: "403".to_owned(),
                message: detail.error.clone(),
            },
            None => DispatchError::from(failure(error)),
        }
    }
    async fn runner(
        &mut self,
        timeout: Duration,
    ) -> Result<(PortRunner<Self>, GatewayCaller), ChatFailure> {
        let area = self.area().map_err(failure)?;
        self.snapshot(&area).await;
        let caller = GatewayCaller {
            key: self.key.as_deref().cloned(),
            key_header: self.key_header.clone(),
            credentials: self.credential_names(),
        };
        let runner = ChatMcpRunner::with_ports(
            self.clone(),
            self.settings.clone(),
            self.execution,
            timeout,
            area.chat.as_ref().map_err(failure)?,
        );
        Ok((runner, caller))
    }
}
type Outcome = Result<CallOutcome, CompletionCallError>;
#[async_trait]
impl McpLoopRunner for McpLlmTools<Json> {
    async fn run(&self, call: &PreparedCall, target: &dyn CallTarget, _: bool) -> Outcome {
        let mut ports = self.clone();
        ports.denied = Arc::default();
        let pending = ports.runner(self.timeout);
        let (runner, caller) = pending.await.map_err(DispatchError::from)?;
        let answer = runner.execute(call, target, Some(caller)).await;
        answer.map_err(|error| {
            if ports.denied.get().is_some() {
                CompletionCallError::from(ports.plan_failure(error))
            } else {
                error
            }
        })
    }
}
impl ChatMcpCall {
    pub(crate) async fn select(
        chat: &PreparedChat,
        deployment: &ChatDeployment,
        ordinary: &Arc<dyn ChatCall>,
    ) -> Result<Arc<dyn ChatCall>, DispatchError> {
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
        let plan = runner
            .plan(&input)
            .await
            .map_err(|error| ports.plan_failure(error))?;
        if plan.mode == CallMode::Direct {
            return Ok(Arc::clone(ordinary));
        }
        let context = gateway_context(&plan, caller).map_err(failure)?;
        Ok(Arc::new(Self {
            server: Arc::clone(&step.server),
            deployment: deployment.clone(),
            runner,
            plan: Arc::new(plan),
            context: Arc::new(context),
            headers: Arc::default(),
            start,
            request: chat.request.clone(),
        }))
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
            return Ok(Reply::Completion(serde_json::from_value(
                serde_json::to_value(result.response)?,
            )?));
        }
        let response = executor.stream(&self.deployment, &request).await?;
        self.headers
            .store(Arc::new(response.response.headers().clone()));
        let stream = async_stream::try_stream! {
            let _lease = response.lease;
            let mut chunks = response.response.bytes_stream();
            let mut parser = SseParser::default();
            while let Some(chunk) = chunks.next().await {
                let bytes = chunk.map_err(|error| ChatError::Http { source:TransportError::sending(error) })?;
                for data in parser.push(&bytes).map_err(|_| ChatError::TooLarge)? {
                    if data == b"[DONE]" { return; }
                    yield serde_json::from_slice(&data)?;
                }
            }
            for data in parser.finish() {
                if data == b"[DONE]" { return; }
                yield serde_json::from_slice(&data)?;
            }
        };
        Ok(Reply::Stream(stream.boxed()))
    }
}

fn add_listing(plan: &ChatMcpPlansResult<Json>, response: &mut Completion) {
    if plan.follow_up.is_some() || plan.openai_tools.is_empty() {
        return;
    }
    let tools = serde_json::json!(plan.openai_tools);
    for choice in &mut response.choices {
        let extra = &mut choice.message.passthrough;
        let key = "provider_specific_fields".to_owned();
        let fields = extra.entry(key).or_insert_with(|| serde_json::json!({}));
        if let Some(map) = fields.as_object_mut() {
            map.insert("mcp_list_tools".to_owned(), tools.clone());
        }
    }
}
#[async_trait]
impl ChatCall for ChatMcpCall {
    fn prepare(&self, request: &ChatRequest) -> Answer<ControlOptions> {
        control_options(request).map_err(ChatFailure::from)
    }
    async fn complete(
        &self,
        _: ChatCallInput<'_>,
        _: ControlOptions,
    ) -> Answer<ChatCompletionAnswer> {
        let first = CompletionTransport::complete(self, &self.plan.initial);
        let reply = first.await.map_err(loop_failure)?;
        let pending = self.runner.run_loop(&self.plan, reply, self, &self.context);
        match pending.await {
            Ok(Reply::Completion(mut response)) => {
                add_listing(&self.plan, &mut response);
                Ok(ChatCompletionAnswer {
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
        let first = CompletionTransport::complete(self, &self.plan.initial)
            .await
            .map_err(loop_failure)?;
        let upstream_headers = self.headers.load().as_ref().clone();
        let transport = self.clone();
        let upstream_time = self.start.elapsed();
        let body = async_stream::try_stream! {
            let result = transport.runner.run_loop(&transport.plan, first, &transport, &transport.context).await.map_err(stream_error)?;
            if let Reply::Stream(mut chunks) = result {
                while let Some(item) = chunks.next().await {
                    let mut chunk = item.map_err(stream_error)?;
                    if transport.plan.follow_up.is_none() && !transport.plan.openai_tools.is_empty() {
                        for choice in chunk.choices.iter_mut().filter(|c| c.finish_reason.is_some()) {
                            let tools = serde_json::to_value(&transport.plan.openai_tools).and_then(serde_json::from_value).map_err(stream_error)?;
                            choice.delta.provider_specific_fields.get_or_insert_default().insert("mcp_list_tools".to_owned(), tools);
                        }
                    }
                    let mut frame: JsonMap = serde_json::from_value(serde_json::to_value(&chunk).map_err(stream_error)?).map_err(stream_error)?;
                    frame.shift_remove("hidden_params");
                    frame.shift_remove("provider_specific_fields");
                    let json = serde_json::to_string(&frame).map_err(stream_error)?;
                    yield format!("data: {json}\n\n").into_bytes();
                }
            }
            yield b"data: [DONE]\n\n".to_vec();
        };
        Ok(ChatStreamAnswer {
            body: body.boxed(),
            upstream_headers,
            upstream_time,
        })
    }
}

fn stream_error<E: Display>(error: E) -> HttpError {
    tracing::warn!(%error,"MCP stream stopped");
    HttpError::Timeout
}
