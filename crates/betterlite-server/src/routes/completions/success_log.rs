use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::operation::text_completion::{ChatCallAnswer, TextCompletionFailure};
use betterlite_core::operation::text_stream::TextStreamAnswer;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;

use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, fail_stream};
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::app::inference::failure_logging::{FailureExit, HookStep, hook_step};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::RouteCall;
use crate::routes::chat::streaming::items::{relay_failure, reported_failure};
use crate::sse_data_generator::types::StreamFailure;

// the inner wrapper's end of stream on the request's own state, and what the generator's except hands post_call_failure_hook once the upstream breaks
pub(super) struct StreamExits {
    pub(super) end: StreamEnd,
    exit: Arc<FailureExit>,
    state: Arc<Mutex<LoggingState>>,
    data: JsonMap,
    key: UserAPIKeyAuth,
}

impl StreamExits {
    // _log_stream_failure_and_raise bills the chunks seen so far and logs the failure, then the generator awaits post_call_failure_hook
    async fn observe(&self, item: &Result<Json, TextCompletionFailure>) {
        let Some(failure) = self.kept_or_raised(item) else {
            return;
        };
        Box::pin(fail_stream(&self.end, &failure)).await;
        let raised = ProxyHookError::Other(failure.message);
        let hook = HookStep {
            data: &self.data,
            error: &raised,
            key: &self.key,
            route: None,
        };
        let logging = Some(self.exit.logging(&self.state));
        let _replacement = Box::pin(hook_step(&self.exit.proxy_logging, hook, logging)).await;
    }

    // a chat chunk joins the log the end of stream assembles; a broken read and the provider's error event raise instead
    fn kept_or_raised(&self, item: &Result<Json, TextCompletionFailure>) -> Option<StreamFailure> {
        let chunk = match item {
            Ok(Json::Object(chunk)) => chunk,
            Ok(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
                return None;
            }
            Err(failed) => return Some(relay_failure(&failed.message)),
        };
        let reported = chunk.get("error");
        if matches!(reported, None | Some(Json::Null)) {
            self.end
                .log
                .stream
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .chunks
                .push(chunk.clone());
            return None;
        }
        let failure = relay_failure(&"the provider sent an error event");
        Some(reported_failure(failure, reported))
    }
}

// the inner CustomStreamWrapper keeps each chat chunk it yields, before the text wrapper turns it into text, and logs a break before it raises
pub(super) fn recorded(
    answer: TextStreamAnswer,
    exits: Option<&Arc<StreamExits>>,
) -> TextStreamAnswer {
    let Some(shared) = exits else {
        return answer;
    };
    let kept = Arc::clone(shared);
    let relayed = answer.body.then(move |item| {
        let reader = Arc::clone(&kept);
        async move {
            Box::pin(reader.observe(&item)).await;
            item
        }
    });
    TextStreamAnswer {
        body: relayed.boxed(),
        ..answer
    }
}

// a bridged chat stream keeps its chunks too; a buffered answer logs through the full reply exit instead
pub(super) fn recorded_chat(
    answer: ChatCallAnswer,
    exits: Option<&Arc<StreamExits>>,
) -> ChatCallAnswer {
    match answer {
        ChatCallAnswer::Streamed(stream) => ChatCallAnswer::Streamed(recorded(stream, exits)),
        ChatCallAnswer::Buffered(result) => ChatCallAnswer::Buffered(result),
    }
}

// the inner wrapper's exits on the request's own state; the proxy arms no text wrapper, so nothing parks it
pub(super) fn stream_exits(
    call: &RouteCall<'_>,
    failure: Option<&Arc<FailureExit>>,
    streaming: bool,
) -> Option<StreamExits> {
    let (Some(step), Some(exit), Some(failed)) = (&call.stepped, &call.exit, failure) else {
        return None;
    };
    if !streaming {
        return None;
    }
    let logged = LoggedRequest {
        state: Arc::clone(&step.logging),
        parking: None,
        success: Arc::clone(&exit.handler),
    };
    let logging = ChatRequestLogging {
        logged: Some(logged),
        tracker: exit.tracker.clone(),
        now: SystemTime::now,
    };
    let end = StreamEnd {
        logging: Arc::new(logging),
        log: ChunkLog::default(),
        // the logging ports read the request's state, never the request data
        request_data: JsonObject::new(),
        tracker: exit.tracker.clone(),
        cache: None,
        failure: Some(Arc::clone(failed)),
    };
    Some(StreamExits {
        end,
        exit: Arc::clone(failed),
        state: Arc::clone(&step.logging),
        data: step.data.clone(),
        key: step.hooks.key.clone(),
    })
}
