use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatStreamAnswer,
};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::stream::SseParser;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use futures_util::future::{Either, select};
use futures_util::{FutureExt as _, Stream, StreamExt as _};
use serde::{Deserialize, de::IgnoredAny};
use tokio::sync::mpsc;

use crate::app::inference::completion_target::CompletionError;
use crate::routes::chat::streaming::ChatCalls;
use crate::usage_ai_chat::model::ModelRequest;

use super::model::SdkUsageChatModel;
use super::wire;

type DeltaResult = Result<String, CompletionError>;

// The SDK collects a bounded list before returning ChatStream. Observe its reads so chat can yield each delta immediately.
pub(super) struct LiveChat {
    pub(super) inner: Arc<ChatCalls>,
    pub(super) output: mpsc::Sender<DeltaResult>,
}

#[async_trait]
impl ChatCall for LiveChat {
    fn prepare(&self, request: &ChatRequest) -> Result<ControlOptions, ChatFailure> {
        self.inner.prepare(request)
    }

    async fn complete(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        self.inner.complete(call, control).await
    }

    async fn stream(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        let mut answer = self.inner.stream(call, control).await?;
        let mut source = answer.body;
        let output = self.output.clone();
        answer.body = async_stream::stream! {
            let mut parser = SseParser::default();
            while let Some(item) = source.next().await {
                let events = item.as_ref().ok().map(|bytes| parser.push(bytes));
                // Let the SDK enforce its total byte limit before emitting any newly decoded deltas.
                yield item;
                match events {
                    Some(Ok(payloads)) => forward(&output, payloads).await,
                    Some(Err(error)) => {
                        let _sent = output.send(Err(CompletionError::from(error))).await;
                        return;
                    }
                    None => return,
                }
            }
            forward(&output, parser.finish()).await;
        }
        .boxed();
        Ok(answer)
    }
}

pub(super) fn open(
    model: &SdkUsageChatModel,
    request: &ModelRequest<'_>,
) -> Result<impl Stream<Item = DeltaResult> + Send + 'static, CompletionError> {
    let client = model.client.clone()?;
    let args = wire::arguments(request, true)?;
    let name = request.model.to_owned();
    let (output, mut input) = mpsc::channel(1);
    let calls = Arc::new(LiveChat {
        inner: Arc::clone(&client.calls),
        output: output.clone(),
    });
    let produce = async move {
        let result = Box::pin(client.invoke(&name, args, calls)).await;
        let failure = match result {
            Ok(CallOutcome::ChatStream(_)) => return,
            Ok(CallOutcome::Response(_) | CallOutcome::ResponsesStream(_)) => {
                CompletionError::Unexpected
            }
            Err(error) => error,
        };
        let _sent = output.send(Err(failure)).await;
    };
    Ok(async_stream::stream! {
        let mut running = Box::pin(produce.fuse());
        loop {
            let receive = Box::pin(input.recv());
            match select(receive, running.as_mut()).await {
                Either::Left((Some(delta), _)) => yield delta,
                Either::Left((None, _)) => break,
                Either::Right(((), _)) => {}
            }
        }
    })
}

async fn forward(output: &mpsc::Sender<DeltaResult>, events: Vec<Vec<u8>>) {
    for payload in events {
        let data = payload.trim_ascii();
        if data.is_empty() || data == b"[DONE]" {
            continue;
        }
        let delta = match serde_json::from_slice::<AnswerChunk>(data) {
            Ok(AnswerChunk { error: Some(_), .. }) => Some(Err(CompletionError::Unexpected)),
            Ok(chunk) => chunk
                .choices
                .into_iter()
                .next()
                .and_then(|choice| choice.delta.content)
                .filter(|text| !text.is_empty())
                .map(Ok),
            Err(source) => Some(Err(CompletionError::from(source))),
        };
        if let Some(item) = delta {
            let _sent = output.send(item).await;
        }
    }
}

// Providers can extend deltas with metadata. Usage chat reads only the first choice's text.
#[derive(Deserialize)]
struct AnswerChunk {
    error: Option<IgnoredAny>,
    #[serde(default)]
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    delta: Delta,
}

#[derive(Deserialize)]
struct Delta {
    content: Option<String>,
}
