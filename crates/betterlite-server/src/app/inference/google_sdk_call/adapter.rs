use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;

use betterlite_core::api::genai::chat_call::{
    CompletionCall, CompletionExecutor, CompletionOutput,
};
use betterlite_http::error::HttpError;
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError};
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::stream::SseParser;
use betterlite_openai::stream::chunk::Chunk;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use thiserror::Error;

const DONE: &[u8] = b"[DONE]";

// litellm.acompletion for a model with no GenAI config: the model_list deployment the router picked, sent through the chat executor
pub struct ChatAdapter {
    pub executor: Arc<ChatExecutor>,
    pub deployment: Option<ChatDeployment>,
}

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("no model_list deployment carries the model id the router picked")]
    NoDeployment,
    #[error("the blocking chat completion is not served on the router path")]
    Blocking,
    #[error("the {name} argument cannot reach a chat deployment")]
    Unsupported { name: &'static str },
    #[error(transparent)]
    Base(#[from] DeploymentError),
    #[error(transparent)]
    Chat(#[from] ChatError),
}

impl CompletionExecutor for ChatAdapter {
    type Error = AdapterError;

    fn completion(&self, _call: CompletionCall) -> Result<CompletionOutput, AdapterError> {
        if self.deployment.is_none() {
            return Err(AdapterError::NoDeployment);
        }
        Err(AdapterError::Blocking)
    }

    fn acompletion(
        &self,
        call: CompletionCall,
    ) -> impl Future<Output = Result<CompletionOutput, AdapterError>> + Send {
        let executor = Arc::clone(&self.executor);
        let chosen = self.deployment.clone();
        async move {
            let deployment = called(chosen.ok_or(AdapterError::NoDeployment)?, &call)?;
            if call.request.stream {
                let response = executor.stream(&deployment, &call.request).await?;
                return Ok(CompletionOutput::Stream(chunks(response.body_stream())));
            }
            let outcome = executor.send(&deployment, &call.request).await?;
            Ok(CompletionOutput::Response(Box::new(outcome.response)))
        }
    }
}

// handler.py's completion kwargs on the router's pick: the call's base, key and organization replace the configured ones
fn called(
    mut deployment: ChatDeployment,
    call: &CompletionCall,
) -> Result<ChatDeployment, AdapterError> {
    // the chat executor writes its own headers, so a caller's extra header is refused instead of dropped
    if call
        .forwarded
        .extra_headers
        .as_ref()
        .is_some_and(|headers| !headers.is_empty())
    {
        return Err(AdapterError::Unsupported {
            name: "extra_headers",
        });
    }
    let Some(params) = &call.litellm_params else {
        return Ok(deployment);
    };
    if let Some(api_base) = &params.api_base
        && *api_base != deployment.api_base
    {
        deployment.override_base(api_base)?;
    }
    if let Some(api_key) = &params.api_key {
        deployment.api_key = Some(api_key.clone());
    }
    if let Some(organization) = &params.organization {
        deployment.organization = Some(organization.clone());
    }
    Ok(deployment)
}

struct ChunkSource {
    body: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    parser: SseParser,
    pending: VecDeque<Vec<u8>>,
}

// The chat relay's SSE reading as plain chunks: the stream ends at [DONE], at the end of the body or at the first error
fn chunks(body: BoxStream<'static, Result<Vec<u8>, HttpError>>) -> BoxStream<'static, Chunk> {
    let source = ChunkSource {
        body,
        parser: SseParser::default(),
        pending: VecDeque::new(),
    };
    stream::unfold(source, next_chunk).boxed()
}

async fn next_chunk(mut source: ChunkSource) -> Option<(Chunk, ChunkSource)> {
    loop {
        while let Some(event) = source.pending.pop_front() {
            if event.as_slice() == DONE {
                return None;
            }
            match Chunk::parse(&event, "", false) {
                Ok(Some(chunk)) => return Some((chunk, source)),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "a chat stream chunk could not be read");
                    return None;
                }
            }
        }
        let bytes = match source.body.next().await? {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!(%error, "the chat stream could not be read");
                return None;
            }
        };
        match source.parser.push(&bytes) {
            Ok(events) => source.pending.extend(events),
            Err(error) => {
                tracing::warn!(%error, "a chat stream event is too large");
                return None;
            }
        }
    }
}
