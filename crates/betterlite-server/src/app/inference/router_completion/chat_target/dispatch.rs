use std::mem;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer,
    TextCallMode,
};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::ChatEndpoint;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::RequestMap;

use crate::routes::chat::streaming::ChatCalls;

// The SDK indexes attachments and dispatch by router ID. Only the gateway needs the executor's key.
pub(super) fn calls_for(
    calls: &Arc<ChatCalls>,
    deployment: &mut ChatDeployment,
    request: &mut RequestMap,
) -> Arc<dyn ChatCall> {
    if let Some(id) = model_info_id(request) {
        if id == deployment.model_id {
            return Arc::<ChatCalls>::clone(calls);
        }
        return Arc::new(AliasedCalls {
            calls: Arc::clone(calls),
            executor_id: mem::replace(&mut deployment.model_id, id.to_owned()),
        });
    }
    // A direct call gets a private dispatch key so it cannot address a startup mock or client.
    let mut info = match request.shift_remove("model_info") {
        Some(Json::Object(fields)) => fields,
        Some(Json::Null | Json::Text(_) | Json::Bool(_) | Json::List(_) | Json::Number(_))
        | None => RequestMap::new(),
    };
    info.insert("id".to_owned(), Json::Text(deployment.model_id.clone()));
    request.insert("model_info".to_owned(), Json::Object(info));
    Arc::<ChatCalls>::clone(calls)
}

struct AliasedCalls {
    calls: Arc<ChatCalls>,
    executor_id: String,
}

#[async_trait]
impl ChatCall for AliasedCalls {
    fn prepare(&self, request: &ChatRequest) -> Result<ControlOptions, ChatFailure> {
        self.calls.prepare(request)
    }

    fn endpoint(&self, deployment: &ChatDeployment) -> ChatEndpoint {
        self.calls.endpoint(deployment)
    }

    async fn complete(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        self.calls.complete(self.for_executor(call), control).await
    }

    async fn stream(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        self.calls.stream(self.for_executor(call), control).await
    }

    async fn text(
        &self,
        call: ChatCallInput<'_>,
        mode: TextCallMode,
    ) -> Result<ChatResult, ChatFailure> {
        self.calls.text(self.for_executor(call), mode).await
    }
}

impl AliasedCalls {
    fn for_executor<'call>(&self, mut call: ChatCallInput<'call>) -> ChatCallInput<'call> {
        call.deployment.model_id.clone_from(&self.executor_id);
        call
    }
}
