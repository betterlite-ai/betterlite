use std::future::{Future, ready};
use std::sync::Arc;
use std::time::Duration;

use betterlite_a2a::completion_bridge::SystemSource;
use betterlite_a2a::completion_bridge::dispatch::BridgeEvents;
use betterlite_a2a::completion_bridge::params::BridgeCall;
use betterlite_a2a::langflow_config::handle_non_streaming as langflow_send;
use betterlite_a2a::pydantic_ai_transformation::send::{
    Delivery, ProjectedMessage, ReplayedStream,
};
use betterlite_a2a::watsonx_run::config::{Answer, Reply};
use betterlite_core::agents::json::AgentJson;
use futures_util::StreamExt as _;
use serde::Serialize;
use tokio::time::sleep;

use super::super::completion::A2aCompletion;
use super::super::error::A2aProviderError;
use super::AgentCoreRequest;
use super::owned::{OwnedCall, langflow_stream};

// LiteLLM's handle_non_streaming and handle_streaming pick the same provider config and differ only in how its answer is delivered
pub(super) trait Delivered: Sized {
    type Pydantic: Delivery<Output: Send> + Send;
    const REPLY: Reply;

    fn pydantic(answer: <Self::Pydantic as Delivery>::Output) -> Result<Self, A2aProviderError>;

    fn watsonx(answer: Answer) -> Result<Self, A2aProviderError>;

    fn agentcore(
        request: AgentCoreRequest<'_>,
    ) -> impl Future<Output = Result<Self, A2aProviderError>> + Send;

    fn langflow(
        completion: &Arc<A2aCompletion>,
        call: &BridgeCall<'_>,
    ) -> impl Future<Output = Result<Self, A2aProviderError>> + Send;
}

// LiteLLM's fake streaming yields each event and then sleeps its delay before the next one
fn paced<T, I>(steps: I) -> BridgeEvents<'static, A2aProviderError>
where
    T: Serialize + Send + 'static,
    I: IntoIterator<Item = (T, Duration)> + Send + 'static,
    I::IntoIter: Send,
{
    async_stream::stream! {
        for (event, delay) in steps {
            yield serde_json::to_value(event).map_err(A2aProviderError::Encode);
            sleep(delay).await;
        }
    }
    .boxed()
}

impl Delivered for AgentJson {
    type Pydantic = ProjectedMessage;
    const REPLY: Reply = Reply::Message;

    fn pydantic(answer: <Self::Pydantic as Delivery>::Output) -> Result<Self, A2aProviderError> {
        serde_json::to_value(answer).map_err(A2aProviderError::Encode)
    }

    fn watsonx(answer: Answer) -> Result<Self, A2aProviderError> {
        match answer {
            Answer::Message(event) => serde_json::to_value(event).map_err(A2aProviderError::Encode),
            Answer::Stream(_) => Err(A2aProviderError::Delivery),
        }
    }

    async fn agentcore(request: AgentCoreRequest<'_>) -> Result<Self, A2aProviderError> {
        let (mut config, call) = request;
        Ok(Box::pin(config.handle_non_streaming(&call)).await?)
    }

    async fn langflow(
        completion: &Arc<A2aCompletion>,
        call: &BridgeCall<'_>,
    ) -> Result<Self, A2aProviderError> {
        let mut source = SystemSource;
        Ok(Box::pin(langflow_send(call, &**completion, &mut source)).await?)
    }
}

// every stream lifetime, since the Send check of handle_streaming's future erases the 'static it returns
impl Delivered for BridgeEvents<'_, A2aProviderError> {
    type Pydantic = ReplayedStream;
    const REPLY: Reply = Reply::Stream;

    fn pydantic(answer: <Self::Pydantic as Delivery>::Output) -> Result<Self, A2aProviderError> {
        Ok(paced(
            answer
                .into_iter()
                .map(|step| (step.event, step.delay_after)),
        ))
    }

    fn watsonx(answer: Answer) -> Result<Self, A2aProviderError> {
        match answer {
            Answer::Stream(steps) => Ok(paced(
                steps.into_iter().map(|step| (step.event, step.delay_after)),
            )),
            Answer::Message(_) => Err(A2aProviderError::Delivery),
        }
    }

    async fn agentcore(request: AgentCoreRequest<'_>) -> Result<Self, A2aProviderError> {
        let (mut config, call) = request;
        let events = Box::pin(config.handle_streaming(&call)).await?;
        Ok(events
            .map(|event| event.map_err(A2aProviderError::from))
            .boxed())
    }

    fn langflow(
        completion: &Arc<A2aCompletion>,
        call: &BridgeCall<'_>,
    ) -> impl Future<Output = Result<Self, A2aProviderError>> + Send {
        ready(Ok(langflow_stream(
            Arc::clone(completion),
            OwnedCall::from(call),
        )))
    }
}
