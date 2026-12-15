use async_trait::async_trait;
use betterlite_bedrock::{
    agentcore_stream::{
        AgentCoreStream, AgentCoreStreamError, StreamLogger, StreamPostCall,
        transport::{HandlerKind, PostRequest, StreamHandler, StreamHead},
    },
    claude_platform_inputs::body::PlatformWarning,
    invoke_agent_reply::wire::ModelResponse,
    model_routes::ParamMap,
};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_oracle_helper_api::{
    error::OrHelperError as _,
    helper::{Helper, HelperResult},
};
use betterlite_provider::{
    bedrock_agent_dispatch::{BedrockAgentResult, DispatchError, Surface, Transport, dispatch},
    bedrock_dispatch::{BedrockChatResult, gateway::service_failure},
    operation::ChatOperation,
};
use futures_util::{StreamExt as _, stream};
use http::{HeaderMap, HeaderValue, header::CONTENT_TYPE};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::Error,
    str,
    sync::{Arc, Mutex, PoisonError},
};
use tokio::runtime::Builder;

mod deployment;
mod tests;

pub(crate) struct Op;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Chat,
    Stream,
    Messages,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    model: String,
    surface: Kind,
    key: Option<SecretString>,
    params: ParamMap,
    headers: BTreeMap<String, String>,
    media: String,
    body: String,
}

impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(execute(input))
    }
}

struct Fixture {
    sent: Mutex<Option<PostRequest>>,
    media: HeaderValue,
    reply: Vec<u8>,
}

#[async_trait]
impl StreamHandler for Fixture {
    fn kind(&self) -> HandlerKind {
        HandlerKind::Async
    }
    async fn post(&self, request: PostRequest) -> Result<StreamHead, TransportError> {
        *self.sent.lock().unwrap_or_else(PoisonError::into_inner) = Some(request);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, self.media.clone());
        let chunks: Vec<_> = self
            .reply
            .chunks(19)
            .map(|part| Ok(part.to_vec()))
            .collect();
        Ok(StreamHead {
            status: 200,
            headers,
            chunks: stream::iter(chunks).boxed(),
        })
    }
}
impl StreamLogger for Fixture {
    fn post_call(&self, _call: StreamPostCall<'_>) {}
}

fn chat(input: &Input) -> Result<ChatOperation, serde_json::Error> {
    let mut fields = input.params.clone();
    fields.insert(
        "extra_headers".to_owned(),
        serde_json::from_value(json!(input.headers))?,
    );
    fields.insert(
        "messages".to_owned(),
        serde_json::from_value(json!([{"role":"user","content":"hello"}]))?,
    );
    Ok(ChatOperation {
        model: input.model.clone(),
        request: serde_json::from_value(json!(fields))?,
        control: ControlOptions::default(),
    })
}

async fn execute(input: &Input) -> HelperResult {
    let mut settings = deployment::settings()?;
    settings.model.clone_from(&input.model);
    settings.api_key.clone_from(&input.key);
    let surface = match input.surface {
        Kind::Chat => Surface::Chat,
        Kind::Stream => Surface::Stream,
        Kind::Messages => Surface::Messages,
    };
    let reply = if input.media == "application/vnd.amazon.eventstream" {
        hex::decode(&input.body).or_value_error()?
    } else {
        input.body.as_bytes().to_vec()
    };
    let fixture = Arc::new(Fixture {
        sent: Mutex::new(None),
        media: HeaderValue::try_from(input.media.as_str()).or_value_error()?,
        reply,
    });
    let handler = Arc::clone(&fixture);
    let transport = Transport {
        handler,
        logger: fixture.as_ref(),
    };
    let result = dispatch(chat(input)?, surface, &settings, transport).await;
    let sent = fixture
        .sent
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let request = sent.as_ref().map(captured).transpose()?;
    let outcome = project(result).await?;
    Ok(json!({"request":request,"result":outcome}))
}

fn captured(sent: &PostRequest) -> HelperResult {
    let headers = &sent.headers;
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    let service = auth.and_then(|value| value.split('/').nth(3));
    let body: ParamMap = serde_json::from_slice(&sent.body)?;
    let names = [
        "x-api-key",
        "anthropic-version",
        "anthropic-workspace-id",
        "x-amzn-bedrock-agentcore-runtime-session-id",
    ];
    let selected = names.map(|name| headers.get(name).and_then(|value| value.to_str().ok()));
    Ok(json!({
        "url":sent.url.as_str(),"service":service,"jwt":auth==Some("Bearer fixture"),"headers":selected,
        "body":body,"stream":sent.stream,
    }))
}

async fn project(result: Result<BedrockAgentResult, DispatchError>) -> HelperResult {
    match result {
        Ok(BedrockAgentResult::Chat(BedrockChatResult::Complete(bytes), warnings)) => {
            let answer: ModelResponse = serde_json::from_slice(&bytes)?;
            let choice = answer
                .choices
                .first()
                .ok_or_else(|| Error::other("no chat choice"))?;
            Ok(
                json!({"content":choice.message.content,"finish":choice.finish_reason,"warnings":drops(warnings)}),
            )
        }
        Ok(BedrockAgentResult::Messages(raw, warnings)) => Ok(
            json!({"message":str::from_utf8(&raw.body).or_value_error()?,"warnings":drops(warnings)}),
        ),
        Ok(BedrockAgentResult::AgentCore(iterator)) => chunks(*iterator).await,
        Ok(BedrockAgentResult::Chat(BedrockChatResult::Stream(mut frames), _)) => {
            let frame = frames
                .next()
                .await
                .transpose()
                .map_err(|failure| Error::other(format!("stream status {}", failure.status)))?;
            Ok(json!({"fake":frame.is_some()}))
        }
        Err(DispatchError::Operation(error)) => {
            let status = service_failure(&error).map(|failure| failure.response().status);
            Ok(json!({"error":status}))
        }
        Err(DispatchError::Stream(AgentCoreStreamError::Provider { status, .. })) => {
            Ok(json!({"error":status}))
        }
        Err(error) => Err(error).or_value_error(),
    }
}

fn drops(warnings: Vec<PlatformWarning>) -> Vec<Vec<String>> {
    warnings
        .into_iter()
        .map(|warning| match warning {
            PlatformWarning::DroppedUnsupported { params } => params,
            PlatformWarning::IgnoredOverride { type_name } => vec![type_name.to_owned()],
        })
        .collect()
}

async fn chunks(mut iterator: AgentCoreStream) -> HelperResult {
    let mut seen = Vec::new();
    while let Some(item) = iterator.next_chunk().await.or_value_error()? {
        let choice = item
            .choices
            .first()
            .ok_or_else(|| Error::other("no stream choice"))?;
        seen.push(json!([choice.delta.content, choice.finish_reason]));
    }
    Ok(json!(seen))
}
