use crate::bedrock_dispatch::{
    BedrockChat, BedrockChatPrepared, BedrockChatResult, NativeAdapter, frames,
    gateway::{Carried, Prepared, failure::mapped_failure, rejected},
    messages,
    platform::live_platform_environment,
    reply,
    transform::Inputs,
    wire,
};
use crate::operation::{ChatOperation, OperationError, OperationRequest, success};
use crate::prepared::{PreparedHttp, PreparedRequest, body::convert, deployment::Deployment};
use crate::provider::Adapter as _;
use betterlite_bedrock::agentcore_stream::{
    AgentCoreStream, AgentCoreStreamError, StreamDeps, StreamLogger, StreamRequest, adapter,
    transport::{HandlerKind, PostRequest, StreamHandler, StreamHead},
};
use betterlite_bedrock::claude_platform_inputs::body::PlatformWarning;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_http::{error::HttpError, proxy::UpstreamResponse};
use futures_util::{FutureExt as _, StreamExt as _};
use std::sync::{Arc, PoisonError};

mod tests;

// B010 constructs this marker before the model and operation are resolved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BedrockAgentRequest;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Chat,
    Stream,
    Messages,
}

#[derive(Debug, Clone)]
pub struct BedrockAgentPrepared(Box<Prepared>);

pub enum BedrockAgentResult {
    Chat(BedrockChatResult, Vec<PlatformWarning>),
    AgentCore(Box<AgentCoreStream>),
    Messages(Box<UpstreamResponse>, Vec<PlatformWarning>),
}

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("unsupported Bedrock agent operation")]
    Unsupported,
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Stream(#[from] AgentCoreStreamError),
    #[error(transparent)]
    Read(#[from] HttpError),
}

pub struct Transport<'call> {
    pub handler: Arc<dyn StreamHandler>,
    pub logger: &'call dyn StreamLogger,
}

impl BedrockAgentRequest {
    pub fn prepare(
        chat: ChatOperation,
        surface: Surface,
        deployment: &Deployment,
    ) -> Result<BedrockAgentPrepared, DispatchError> {
        let (_, runtime, _) = deployment.bedrock()?;
        let request = match surface {
            Surface::Chat | Surface::Messages => OperationRequest::Chat(Box::new(chat)),
            Surface::Stream => OperationRequest::Stream(Box::new(chat)),
        };
        let prepared = BedrockChat::Runtime.prepare(&request, deployment, &runtime.catalog)?;
        let PreparedRequest::BedrockChat(BedrockChatPrepared(mut inner)) = prepared else {
            return Err(DispatchError::Unsupported);
        };
        let call = &mut inner.completion;
        if !matches!(
            call.tag,
            Tag::AgentCore | Tag::InvokeAgent | Tag::ClaudePlatform
        ) {
            return Err(DispatchError::Unsupported);
        }
        if surface == Surface::Messages {
            let binding = messages(&deployment.model)
                .map_err(rejected)?
                .ok_or(DispatchError::Unsupported)?;
            let NativeAdapter::ClaudePlatform(validate) = binding.adapter else {
                return Err(DispatchError::Unsupported);
            };
            call.native = Some(validate);
            call.model.clone_from(&deployment.model);
        }
        Ok(BedrockAgentPrepared(inner))
    }
}

pub async fn dispatch(
    chat: ChatOperation,
    surface: Surface,
    deployment: &Deployment,
    transport: Transport<'_>,
) -> Result<BedrockAgentResult, DispatchError> {
    let BedrockAgentPrepared(inner) = BedrockAgentRequest::prepare(chat, surface, deployment)?;
    let (shared, runtime, index) = deployment.bedrock()?;
    let call = &inner.completion;
    let inputs = Inputs {
        runtime,
        index,
        chat: &inner.chat,
        call,
        deployment,
        platform: &live_platform_environment(&shared.secrets, call, runtime, index).await?,
    };
    let signed = wire::request(shared, &inputs).boxed().await?;
    let http = wire::http(signed.request, deployment.timeout)?.http;
    if call.tag == Tag::AgentCore && call.stream.0 {
        return live(&inputs, http, transport).await;
    }
    let stream = call.stream.0 && !signed.fake;
    let data = serde_json::from_slice(&http.body).map_err(rejected)?;
    let head = post(http, stream, transport).await?;
    if stream && head.status < 400 {
        return streaming(&inner, head, signed.json_mode, signed.warnings);
    }
    let state = Carried {
        plan: signed.plan,
        json_mode: signed.json_mode,
        fake: None,
    };
    let response = buffered(head, runtime.remote.client.limits.body_bytes).await?;
    let raw = success(mapped_failure(&inner, response, BedrockChat::NAME))?;
    if call.native.is_some() {
        return Ok(BedrockAgentResult::Messages(Box::new(raw), signed.warnings));
    }
    let body = reply::decode(&inputs, shared, &raw, data, &state)
        .boxed()
        .await?;
    let result = inner.buffered_result(body)?;
    Ok(BedrockAgentResult::Chat(result, signed.warnings))
}

fn streaming(
    inner: &Prepared,
    head: StreamHead,
    json_mode: Option<bool>,
    warnings: Vec<PlatformWarning>,
) -> Result<BedrockAgentResult, DispatchError> {
    inner
        .carried
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .json_mode = json_mode;
    let frames = frames::stream(inner, head, "bedrock")?;
    Ok(BedrockAgentResult::Chat(
        BedrockChatResult::Stream(frames),
        warnings,
    ))
}

async fn post(
    http: PreparedHttp,
    stream: bool,
    transport: Transport<'_>,
) -> Result<StreamHead, OperationError> {
    let post = PostRequest {
        url: http.url,
        headers: http.headers,
        body: http.body,
        stream,
        deadline: http.deadline,
    };
    transport
        .handler
        .post(post)
        .await
        .map_err(OperationError::from)
}

async fn live(
    inputs: &Inputs<'_>,
    http: PreparedHttp,
    transport: Transport<'_>,
) -> Result<BedrockAgentResult, DispatchError> {
    let request = StreamRequest {
        model: &inputs.call.model,
        api_base: http.url.as_str(),
        headers: http.headers,
        data: &serde_json::from_slice(&http.body).map_err(rejected)?,
        signed_json_body: Some(&http.body),
        messages: &convert(&inputs.chat.request.messages)?,
    };
    let deps = StreamDeps {
        supplied: None,
        default: transport.handler,
        ids: Arc::new(inputs.runtime.sources),
        logger: transport.logger,
    };
    let stream = adapter::open(&request, &deps, HandlerKind::Async).await?;
    Ok(BedrockAgentResult::AgentCore(Box::new(stream)))
}

async fn buffered(mut head: StreamHead, limit: usize) -> Result<UpstreamResponse, HttpError> {
    let mut body = Vec::new();
    while let Some(part) = head.chunks.next().await {
        let bytes = part?;
        if body.len().saturating_add(bytes.len()) > limit {
            return Err(HttpError::TooLarge { limit });
        }
        body.extend(bytes);
    }
    Ok(UpstreamResponse {
        status: head.status,
        headers: head.headers,
        body,
    })
}
