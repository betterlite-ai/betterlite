pub mod error;
mod reply;
mod request;
mod tests;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::capability_classifier::call::{CapabilityCall, CapabilityCompletion};
use betterlite_router::capability_forecast::prompt::response_format;
use betterlite_router::classifier_context::native::NativePayload;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};

use self::error::ClassifierPortError;
use self::reply::{chat_reply, responses_reply};
use self::request::classifier_request;

// the router a complexity router belongs to: the chat leg, and the Responses leg an encrypted delegated task takes
#[async_trait]
pub trait ClassifierRouter: Send + Sync {
    async fn acompletion(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError>;
    async fn aresponses(&self, request: RequestMap) -> Result<GenericOutcome, GenericError>;
}

pub struct RouterClassifier {
    pub router: Arc<dyn ClassifierRouter>,
}

// _call_classifier_model's inputs, borrowed from whichever classifier call makes it
pub struct CallView<'call> {
    pub model: &'call str,
    pub messages: &'call [ChatMessage],
    pub response_format: Json,
    pub reasoning_effort: Option<&'call str>,
    // the Responses form of a delegated task; None sends the chat-completions form
    pub native: Option<&'call NativePayload>,
    // sent as max_tokens on the chat leg and max_output_tokens on the Responses leg
    pub output_limit: Option<u32>,
    pub timeout: Duration,
    pub metadata: &'call RequestKwargs,
    pub proxy_server_request: &'call Json,
    pub turn_off_message_logging: Option<bool>,
    pub session: &'call RequestKwargs,
}

// _call_classifier_model: one router call with no retry and no fallback, read back as its text and cost
pub async fn call_classifier_model(
    router: &dyn ClassifierRouter,
    view: &CallView<'_>,
) -> Result<ClassifierReply, ClassifierCallError> {
    let request = classifier_request(view)?;
    let reply = match view.native {
        None => router
            .acompletion(request)
            .await
            .map_err(ClassifierPortError::from)
            .and_then(chat_reply),
        Some(_native) => router
            .aresponses(request)
            .await
            .map_err(ClassifierPortError::from)
            .and_then(responses_reply),
    };
    reply.map_err(ClassifierCallError::from)
}

// the tier and capability calls carry the same send fields under the same names, so one body serves both traits
macro_rules! router_completion {
    ($completion:ident, $call:ident, $bound:ident, $format:expr, $limit:expr) => {
        #[async_trait]
        impl $completion for RouterClassifier {
            async fn complete(
                &self,
                $bound: &$call,
            ) -> Result<ClassifierReply, ClassifierCallError> {
                // serde_json's Value sorts object keys in this workspace, and the text keeps the format's field order
                let text = serde_json::to_string($format).map_err(ClassifierPortError::from)?;
                let format: Json =
                    serde_json::from_str(&text).map_err(ClassifierPortError::from)?;
                let view = CallView {
                    model: &$bound.model,
                    messages: &$bound.messages,
                    response_format: format,
                    reasoning_effort: $bound.reasoning_effort.as_deref(),
                    native: $bound.native.as_ref(),
                    output_limit: $limit,
                    timeout: $bound.timeout,
                    metadata: &$bound.metadata,
                    proxy_server_request: &$bound.proxy_server_request,
                    turn_off_message_logging: $bound.turn_off_message_logging,
                    session: &$bound.session,
                };
                call_classifier_model(self.router.as_ref(), &view).await
            }
        }
    };
}

router_completion!(
    ClassifierCompletion,
    ClassifierCall,
    call,
    &call.response_format,
    None
);
// the body the capability prompt builds for the mode, never the mode enum's own serialization
router_completion!(
    CapabilityCompletion,
    CapabilityCall,
    call,
    &response_format(call.response_format),
    Some(call.max_output_tokens)
);
