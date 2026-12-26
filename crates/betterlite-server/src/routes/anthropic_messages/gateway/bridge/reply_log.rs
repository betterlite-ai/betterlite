use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::arguments::json::Object;
use chrono::Utc;

use super::super::chat::{ChatCallContext, GatewayChatCompletion};
use crate::app::inference::chat_stream::end_of_stream::StreamEnd;
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::snapshot::chunk_log;
use crate::app::inference::success_logging::chat_reply;

impl ChatCallContext {
    // the inner call's own body and the instant it answered, kept until the handler returned
    pub(crate) fn record_reply(&self, body: &[u8]) {
        match chat_reply(body, Utc::now().fixed_offset()) {
            Ok(reply) => {
                *self.answered.lock().unwrap_or_else(PoisonError::into_inner) = Some(reply);
            }
            Err(error) => tracing::warn!(%error, "the bridged chat reply is not logged"),
        }
    }

    // CustomStreamWrapper's end-of-stream log on the request's state; a call without that state logs nothing
    pub(crate) fn stream_end(&self, fields: &Object, model: &str) -> Option<StreamEnd> {
        let state = self.logging.as_ref()?;
        let exit = self.exit.as_ref()?;
        let data = match serde_json::to_value(fields).and_then(serde_json::from_value::<JsonObject>)
        {
            Ok(data) => data,
            Err(error) => {
                tracing::warn!(%error, "the bridged stream is not logged");
                return None;
            }
        };
        let logging = Arc::new(ChatRequestLogging {
            logged: Some(LoggedRequest {
                state: Arc::clone(state),
                parking: None,
                success: Arc::clone(&exit.handler),
            }),
            tracker: exit.tracker.clone(),
            now: SystemTime::now,
        });
        Some(StreamEnd {
            logging,
            log: chunk_log(&data, model),
            request_data: data,
            tracker: exit.tracker.clone(),
            // the messages route runs no response cache step, so the bridged stream stores no answer
            cache: None,
            // the bridged call carries no failure exit, so a broken stream posts nothing on the request's state
            failure: None,
        })
    }
}

// utils.py's innermost wrapper claims the request's log with the chat reply; a request that defers for post-call guardrails leaves it to the route's exit
pub(super) fn log_inner_reply(chat: &GatewayChatCompletion) {
    let Some(context) = chat.context.as_ref() else {
        return;
    };
    let (Some(state), Some(exit)) = (context.logging.as_ref(), context.exit.as_ref()) else {
        return;
    };
    let answered = context
        .answered
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(reply) = answered else {
        return;
    };
    let deferred = state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .deferred
        .defer_async_logging;
    if !deferred {
        exit.log_full_reply(state, reply);
    }
}
