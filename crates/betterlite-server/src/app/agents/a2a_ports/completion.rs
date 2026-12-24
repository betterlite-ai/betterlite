use std::sync::Arc;

use betterlite_a2a::completion_bridge::completion::{
    CompletionCall, CompletionChunk, CompletionPort, StreamedChunks,
};
use betterlite_a2a::completion_bridge::wire::ModelResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_error::error::ErrorClass;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::completion_request::ports::ProviderLookup;
use futures_util::StreamExt as _;
use futures_util::stream::iter;
use secrecy::SecretString;
use serde::Deserialize;

use super::error::A2aCompletionError;
use crate::app::inference::completion_target::{Client, CompletionError};
use crate::routes::chat::streaming::ChatCalls;

// The litellm_params keys litellm.acompletion reads to pick the provider, its base and its key
#[derive(Deserialize)]
struct Routing {
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    api_key: Option<SecretString>,
    #[serde(default)]
    custom_llm_provider: Option<String>,
}

// LiteLLM's litellm.acompletion for the bridge: the direct SDK call, never the router, so model_list gives it nothing
pub(crate) struct A2aCompletion {
    pub(crate) client: Arc<Client>,
}

fn failure(client: &Client, model: &str, error: CompletionError) -> A2aCompletionError {
    let raised = match error {
        CompletionError::Call(call) => *call,
        other @ (CompletionError::Setup(_)
        | CompletionError::Redaction(_)
        | CompletionError::Resolve(_)
        | CompletionError::Deployment(_)
        | CompletionError::Json(_)
        | CompletionError::Event(_)
        | CompletionError::Unexpected) => client.deployment_error(model, other),
    };
    // these are litellm.BadRequestError subclasses, which the A2A route answers with -32602 and HTTP 400
    if matches!(
        raised.class,
        ErrorClass::BadRequest(_)
            | ErrorClass::ContextWindowExceeded(_)
            | ErrorClass::ContentPolicyViolation(_)
            | ErrorClass::UnsupportedParams(_)
    ) {
        A2aCompletionError::BadRequest(Box::new(raised))
    } else {
        A2aCompletionError::Failed(Box::new(raised))
    }
}

impl A2aCompletion {
    async fn run(&self, call: CompletionCall) -> Result<CallOutcome, A2aCompletionError> {
        let fields = AgentJson::Object(call.extra.clone().into_iter().collect());
        let routing = Routing::deserialize(&fields).map_err(A2aCompletionError::Params)?;
        let args: RequestMap = serde_json::to_value(&call)
            .and_then(serde_json::from_value)
            .map_err(A2aCompletionError::Params)?;
        let lookup = ProviderLookup {
            model: &call.model,
            custom_llm_provider: routing.custom_llm_provider.as_deref(),
            api_base: routing.api_base.as_deref(),
            api_key: routing.api_key.as_ref(),
        };
        let calls = Arc::<ChatCalls>::clone(&self.client.calls);
        Box::pin(self.client.invoke_with(&lookup, args, calls))
            .await
            .map_err(|error| failure(&self.client, &call.model, error))
    }
}

impl CompletionPort for A2aCompletion {
    type Error = A2aCompletionError;

    async fn complete(&self, call: CompletionCall) -> Result<ModelResponse, A2aCompletionError> {
        match self.run(call).await? {
            CallOutcome::Response(answer) => serde_json::to_value(answer)
                .and_then(serde_json::from_value::<ModelResponse>)
                .map_err(A2aCompletionError::Decode),
            CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_) => {
                Err(A2aCompletionError::Unexpected)
            }
        }
    }

    async fn stream(
        &self,
        call: CompletionCall,
    ) -> Result<StreamedChunks<A2aCompletionError>, A2aCompletionError> {
        match self.run(call).await? {
            CallOutcome::ChatStream(answer) => {
                let chunks = serde_json::to_value(answer.model_response)
                    .and_then(serde_json::from_value::<Vec<CompletionChunk>>)
                    .map_err(A2aCompletionError::Decode)?;
                Ok(iter(chunks.into_iter().map(Ok)).boxed())
            }
            CallOutcome::Response(_) | CallOutcome::ResponsesStream(_) => {
                Err(A2aCompletionError::Unexpected)
            }
        }
    }
}
