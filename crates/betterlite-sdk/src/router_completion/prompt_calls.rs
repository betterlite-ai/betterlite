use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::acompletion::{RouterAsyncAttempt, finish_outcome};
use super::answer_metadata::{ASYNC_CALL, timed_call};
use super::support::{AttemptContext, message_list, text_field};
use super::types::{AsyncAnswer, AsyncAttempt, Deployment, PromptCalls, RouterError};
use super::{CHAT_SURFACE, ORIGINAL_FUNCTION};
use crate::call_setup::RequestMap;

impl PromptCalls<'_> {
    // litellm.acompletion(**kwargs) once original_function is popped; model_info and the kwargs stand in for a deployment.
    pub async fn direct(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        request.shift_remove(ORIGINAL_FUNCTION);
        let model = text_field(&request, "model")?.to_owned();
        let model_info = if let Some(Json::Object(info)) = request.get("model_info") {
            info.clone()
        } else {
            JsonObject::new()
        };
        let context = AttemptContext {
            messages: Json::List(message_list(&request)?),
            stream_request: request.clone(),
            deployment: Deployment {
                model_name: model.clone(),
                litellm_params: request.clone(),
                model_info,
            },
            model_name: Some(model.clone()),
            group: model,
            request,
            scope: self.1.clone(),
        };
        let parts = self.0.parts.as_ref();
        let compaction = parts.compaction.begin(CHAT_SURFACE);
        let arguments = context.request.clone();
        let target = parts.async_target.as_ref();
        let logging = self.1.logging.as_ref();
        let answered = timed_call(parts, target, ASYNC_CALL, arguments, logging).await?;
        finish_outcome(self.0, &context, &compaction, None, answered).await
    }

    // async_function_with_fallbacks: B310 walking an attempt that runs one deployment.
    pub async fn with_fallbacks(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let attempt: Arc<dyn AsyncAttempt> = Arc::new(RouterAsyncAttempt {
            router: self.0.clone(),
            compaction: self.0.parts.compaction.begin(CHAT_SURFACE),
            scope: self.1.clone(),
        });
        let run = self.0.fallback_run(request, self.1.caller.clone());
        self.0.parts.fallbacks.run(Box::new(run), attempt).await
    }
}
