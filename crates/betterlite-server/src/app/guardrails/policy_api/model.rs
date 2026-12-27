use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::chat::{ChatMessage, MessageContent, Role};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use betterlite_server_ops::policy_template_routes::model::{
    CompetitorModelClient, ModelClientError, ROUTER_NOT_INITIALIZED,
};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use futures_util::{Stream, stream};
use indexmap::IndexMap;
use serde_json::Number;
use thiserror::Error;

use crate::app::inference::router_completion::RouterPortError;
use crate::proxy_router::handle::RouterHandle;

#[derive(Clone)]
pub(super) struct RouterCompetitorClient {
    pub(super) router: Arc<RouterHandle>,
    pub(super) completion: Result<RouterCompletion, Arc<RouterPortError>>,
}

#[derive(Debug, Error)]
enum PolicyApiError {
    #[error("{ROUTER_NOT_INITIALIZED}")]
    NoRouter,
    #[error("could not initialize router completion")]
    Setup(#[from] Arc<RouterPortError>),
    #[error("invalid competitor temperature")]
    Temperature,
    #[error("invalid competitor completion data")]
    Data(#[from] serde_json::Error),
    #[error("competitor model request failed")]
    Call(#[from] Box<RouterError>),
    #[error("unexpected competitor completion response")]
    Unexpected,
}

impl From<PolicyApiError> for ModelClientError {
    fn from(error: PolicyApiError) -> Self {
        Self {
            message: error.to_string(),
        }
    }
}

impl RouterCompetitorClient {
    async fn request(
        &self,
        model: &str,
        prompt: &str,
        temperature: f64,
        streaming: bool,
    ) -> Result<AsyncAnswer, PolicyApiError> {
        if self.router.get().is_none() {
            return Err(PolicyApiError::NoRouter);
        }
        let service = self.completion.as_ref().map_err(Arc::clone)?;
        let message = ChatMessage {
            role: Role::User,
            content: Some(MessageContent::Text(prompt.to_owned())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            passthrough: IndexMap::new(),
        };
        let messages = serde_json::from_value(serde_json::to_value([message])?)?;
        let number = Number::from_f64(temperature).ok_or(PolicyApiError::Temperature)?;
        let mut args = RequestMap::from([
            (String::from("model"), Json::Text(model.to_owned())),
            (String::from("messages"), messages),
            (String::from("temperature"), Json::Number(number)),
        ]);
        if streaming {
            args.insert(String::from("stream"), Json::Bool(true));
        }
        Ok(Box::pin(service.acompletion(args, None, None))
            .await
            .map_err(Box::new)?)
    }
}

fn delta(value: Json) -> Result<String, PolicyApiError> {
    let chunk: Option<Chunk> = serde_json::from_value(serde_json::to_value(value)?)?;
    Ok(chunk
        .and_then(|item| item.choices.into_iter().next())
        .and_then(|choice| choice.delta)
        .and_then(|part| part.content)
        .unwrap_or_default())
}

impl CompetitorModelClient for RouterCompetitorClient {
    async fn complete(
        &self,
        model: &str,
        prompt: &str,
        temperature: f64,
    ) -> Result<String, ModelClientError> {
        let answer = self.request(model, prompt, temperature, false).await?;
        completion_text(answer)
            .await
            .map_err(ModelClientError::from)
    }

    async fn stream_text(
        &self,
        model: &str,
        prompt: &str,
        temperature: f64,
    ) -> Result<impl Stream<Item = Result<String, ModelClientError>> + Send, ModelClientError> {
        let answer = self.request(model, prompt, temperature, true).await?;
        let AsyncAnswer::Stream(source) = answer else {
            return Err(ModelClientError::from(PolicyApiError::Unexpected));
        };
        Ok(stream::try_unfold(source, |mut chunks| async move {
            let result = chunks
                .next_chunk()
                .await
                .map_err(Box::new)
                .map_err(PolicyApiError::Call)
                .and_then(|value| value.map(delta).transpose());
            match result {
                Ok(Some(content)) => Ok(Some((content, chunks))),
                Ok(None) => {
                    chunks.close().await;
                    Ok(None)
                }
                Err(error) => {
                    chunks.close().await;
                    Err(ModelClientError::from(error))
                }
            }
        }))
    }
}

async fn completion_text(answer: AsyncAnswer) -> Result<String, PolicyApiError> {
    let body = match answer {
        AsyncAnswer::Response(body) => body,
        AsyncAnswer::Stream(mut source) => {
            source.close().await;
            return Err(PolicyApiError::Unexpected);
        }
    };
    let response: ChatResponse = serde_json::from_value(serde_json::to_value(body)?)?;
    Ok(response
        .choices
        .into_iter()
        .next()
        .and_then(|choice| choice.message.content)
        .unwrap_or_default())
}

mod tests;
