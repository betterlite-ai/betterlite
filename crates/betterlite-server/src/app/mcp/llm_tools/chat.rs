use super::{McpLlmTools, credential_names};
use crate::{
    routes::chat::PreparedChat, server::chat_setup::provider_call::control_options,
    state::ServerState,
};
use async_trait::async_trait;
use betterlite_core::api::responses_mcp_discovery::servers::gateway_server_names;
use betterlite_core::api::responses_mcp_execute::records::CallContext;
use betterlite_core::{
    api::{
        chat_mcp_loop::{
            error::ChatMcpError,
            records::{ChatMcpLoopResult as Reply, Completion, CompletionTransport},
        },
        chat_mcp_plans::records::{ChatMcpPlansInput, ChatMcpPlansResult, InitialCall},
        responses_mcp_selection::{ports::McpServerRegistry as _, tools::should_use_mcp_gateway},
    },
    operation::chat::{
        ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatStreamAnswer,
    },
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::{error::HttpError, proxy::transport_error::TransportError};
use betterlite_models::{controls::control_options::ControlOptions, decisions::Json};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::{
    chat::{ChatRequest, deployment::ChatDeployment, execution::ChatError},
    stream::SseParser,
};
use betterlite_sdk::mcp_loop::{
    PortRunner, gateway_context, runner::ChatMcpRunner, service::McpServiceError,
};
use futures_util::StreamExt as _;
use http::HeaderMap;
use indexmap::IndexMap;
use std::{fmt::Display, sync::Arc, time::Instant};

#[derive(Clone)]
pub(crate) struct ChatMcpCall {
    server: Arc<ServerState>,
    deployment: ChatDeployment,
    runner: PortRunner<McpLlmTools<Json>>,
    ports: McpLlmTools<Json>,
    request: ChatRequest,
    input: ChatMcpPlansInput<Json>,
}
fn failure<E: Display>(error: E) -> ChatFailure {
    tracing::warn!(%error, "MCP chat request failed");
    ChatFailure::Internal {
        message: error.to_string(),
    }
}
type Answer<T> = Result<T, ChatFailure>;

struct Round {
    start: Instant,
    plan: ChatMcpPlansResult<Json>,
    first: Reply<'static>,
    context: CallContext,
}
impl ChatMcpCall {
    async fn begin(&self) -> Answer<Round> {
        let start = Instant::now();
        let plan = self.runner.plan(&self.input).await.map_err(failure)?;
        if let Some(discovery) = &plan.discovery
            && discovery.allowed_server_names.is_empty()
        {
            let names = gateway_server_names(self.input.tools.as_deref().unwrap_or_default());
            if !names.is_empty() {
                let message = McpServiceError::Denied(names.join(", ")).to_string();
                let body = serde_json::json!({"error":{"message":message,"type":"permission_error","param":null,"code":"403"}});
                let response = UpstreamResponse {
                    status: 403,
                    headers: HeaderMap::new(),
                    body: body.to_string().into_bytes(),
                };
                return Err(ChatFailure::Route(ChatError::Provider {
                    response: Box::new(response),
                }));
            }
        }
        let first = match CompletionTransport::complete(self, &plan.initial).await {
            Ok(reply) => reply,
            Err(ChatMcpError::Completion(source)) => return Err(ChatFailure::Route(source)),
            Err(error) => return Err(failure(error)),
        };
        let ports = &self.ports;
        let context = gateway_context(
            &plan,
            ports.key.as_deref().cloned(),
            ports.key_header.clone(),
            credential_names(&ports.registered_servers()),
        )
        .map_err(failure)?;
        Ok(Round {
            start,
            plan,
            first,
            context,
        })
    }

    pub(crate) fn select(
        chat: &PreparedChat,
        deployment: &ChatDeployment,
    ) -> Option<Arc<dyn ChatCall>> {
        let step = chat.stepped.as_ref()?;
        let request = &chat.request;
        let tools = request.tools.as_ref()?;
        let mut input: ChatMcpPlansInput<Json> = serde_json::from_value(serde_json::json!({
            "model":deployment.litellm_model,"messages":request.messages,
            "tools":tools,"stream":request.stream,"request":step.hooked.data
        }))
        .ok()?;
        if !should_use_mcp_gateway(input.tools.as_deref()?) {
            return None;
        }
        let mut ports = McpLlmTools::from_state(&step.server);
        ports.key = Some(Arc::new(step.hooked.hooks.key.clone()));
        input.request.user_api_key_auth = Some(Json::Object(IndexMap::new()));
        Some(Arc::new(Self {
            server: Arc::clone(&step.server),
            deployment: deployment.clone(),
            runner: ChatMcpRunner::with_ports(
                ports.clone(),
                ports.settings.clone(),
                step.server.config.sections.responses_mcp_execute,
                deployment.timeout,
            ),
            ports,
            request: request.clone(),
            input,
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
            return Ok(Reply::Completion(serde_json::from_value(
                serde_json::to_value(result.response)?,
            )?));
        }
        let response = executor.stream(&self.deployment, &request).await?;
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
impl Round {
    async fn finish(self, call: &ChatMcpCall) -> Answer<ChatCompletionAnswer> {
        let result = call
            .runner
            .run_loop(&self.plan, self.first, call, &self.context)
            .await;
        let Reply::Completion(mut response) = result.map_err(failure)? else {
            return Err(ChatFailure::Mismatched);
        };
        add_listing(&self.plan, &mut response);
        Ok(ChatCompletionAnswer {
            body: serde_json::to_vec(&response).map_err(failure)?,
            upstream_time: self.start.elapsed(),
            upstream_headers: HeaderMap::new(),
        })
    }
    fn into_stream(self, transport: ChatMcpCall) -> ChatStreamAnswer {
        let upstream_time = self.start.elapsed();
        let body = async_stream::try_stream! {
            let result = transport.runner.run_loop(&self.plan, self.first, &transport, &self.context).await.map_err(stream_error)?;
            if let Reply::Stream(mut chunks) = result {
                while let Some(item) = chunks.next().await {
                    let mut chunk = item.map_err(stream_error)?;
                    if self.plan.follow_up.is_none() && !self.plan.openai_tools.is_empty() {
                        for choice in chunk.choices.iter_mut().filter(|c| c.finish_reason.is_some()) {
                            let tools = serde_json::to_value(&self.plan.openai_tools).and_then(serde_json::from_value).map_err(stream_error)?;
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
        ChatStreamAnswer {
            body: body.boxed(),
            upstream_headers: HeaderMap::new(),
            upstream_time,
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
        self.begin().await?.finish(self).await
    }
    async fn stream(&self, _: ChatCallInput<'_>, _: ControlOptions) -> Answer<ChatStreamAnswer> {
        Ok(self.begin().await?.into_stream(self.clone()))
    }
}

fn stream_error<E: Display>(error: E) -> HttpError {
    tracing::warn!(%error,"MCP stream stopped");
    HttpError::Timeout
}
