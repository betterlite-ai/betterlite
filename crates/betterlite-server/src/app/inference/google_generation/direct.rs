use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_vertex::genai::session::Entry;

use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{Context, MessagesCallError};

// a second dispatch on one call finds the state lent out; LiteLLM's direct branch calls the SDK once
const LENT: u16 = 500;

// litellm.agenerate_content(**data) on the direct branch. The steps take only the data, so this call's logging state rides in the dispatch and the steps are built per call.
pub(super) struct DirectCall {
    pub(super) sdk_call: Arc<GoogleSdkCall>,
    pub(super) entry: Entry,
    // lent to the SDK call while it runs, since a std guard cannot cross its awaits, and back for the stream cleanup after
    pub(super) logging: Arc<Mutex<Option<LoggingState>>>,
}

#[async_trait]
impl MessagesDispatch for DirectCall {
    async fn dispatch(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        let lent = self
            .logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(mut state) = lent else {
            return Err(MessagesCallError::Context(Context {
                status: LENT,
                message: "the call's logging state is already lent to the SDK call".to_owned(),
            }));
        };
        let answered = Box::pin(self.sdk_call.call(data, &mut state, self.entry)).await;
        *self.logging.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        answered
    }
}
