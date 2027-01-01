use std::slice;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::SystemTime;

use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::{DateTime, FixedOffset, Utc};

use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, finish_stream};
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::sse_data_generator::types::CollectedStream;
use crate::state::ServerState;

#[derive(Clone, Copy)]
struct AttemptClock(fn() -> SystemTime);

impl SuccessClock for AttemptClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::<Utc>::from((self.0)()).fixed_offset()
    }
}

// function_setup opens a Logging object for an attempt no caller handed one, so the selector hooks still see its outcome
pub(super) struct OwnAttempt {
    logging: OwnCallLogging,
    clock: AttemptClock,
    pub(super) handle: LoggingHandle,
}

impl OwnAttempt {
    // a server that is gone, or whose logging wiring never started, leaves the attempt unlogged as before startup
    pub(super) fn open(
        server: &Weak<ServerState>,
        request: &RequestMap,
        now: fn() -> SystemTime,
    ) -> Option<Self> {
        let state = server.upgrade()?;
        let logging = match OwnCallLogging::for_server(&state) {
            Ok(logging) => logging,
            Err(error) => {
                tracing::warn!(%error, "a routed attempt without a logging object logs nothing");
                return None;
            }
        };
        match logging.start(request) {
            Ok(handle) => Some(Self {
                logging,
                clock: AttemptClock(now),
                handle,
            }),
            Err(error) => {
                tracing::warn!(%error, "a routed attempt without a logging object logs nothing");
                None
            }
        }
    }

    // Failures already passed through the stamped handle. Only this attempt owns its success log.
    pub(super) fn served(&self, outcome: &CallOutcome) {
        match outcome {
            CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => {
                let answered_at = self.clock.now();
                self.logging
                    .served(&self.handle, SuccessResult::Chat(body.clone()), answered_at);
            }
            CallOutcome::ChatStream(stream) => self.finish_buffered(&stream.model_response),
        }
    }

    // The SDK has already drained the provider stream. Use the same assembly and dispatch as the chat relay.
    fn finish_buffered(&self, response: &Json) {
        let chunks = match response {
            Json::List(items) => items.as_slice(),
            Json::Object(_) => slice::from_ref(response),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => &[],
        };
        let collected = self.collected(chunks);
        let success = &self.logging.success;
        // Stream dispatch asks its success handler for the end time after assembly.
        let mut handler = success.handler.as_ref().clone();
        handler.clock = Arc::new(self.clock);
        let logged = LoggedRequest {
            state: Arc::clone(&self.handle.state),
            parking: None,
            success: Arc::new(handler),
        };
        let end = StreamEnd {
            logging: Arc::new(ChatRequestLogging {
                logged: Some(logged),
                tracker: success.tracker.clone(),
                now: self.clock.0,
            }),
            log: ChunkLog {
                stream: Arc::new(Mutex::new(collected)),
            },
            request_data: JsonObject::new(),
            tracker: success.tracker.clone(),
            cache: None,
            failure: None,
        };
        let _dispatch = success
            .tracker
            .spawn(async move { finish_stream(&end).await });
    }

    fn collected(&self, chunks: &[Json]) -> CollectedStream {
        let mut records = Vec::with_capacity(chunks.len());
        for item in chunks {
            if let Json::Object(chunk) = item {
                records.push(chunk.clone());
            } else {
                tracing::warn!("the chat stream included a non-object chunk");
            }
        }
        let state = self
            .handle
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        CollectedStream {
            chunks: records,
            messages: state.messages.clone(),
            model: Some(state.model.clone()),
        }
    }
}
