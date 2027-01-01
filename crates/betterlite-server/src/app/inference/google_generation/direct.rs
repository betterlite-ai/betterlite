use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_vertex::genai::session::Entry;

use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::app::inference::router_routing::failure::class_failure;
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

// The lent state goes back into its slot when the call ends or its future is dropped, as when a failing during-call hook ends the gather
struct Lent<'slot> {
    slot: &'slot Mutex<Option<LoggingState>>,
    state: Option<LoggingState>,
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        }
    }
}

#[async_trait]
impl MessagesDispatch for DirectCall {
    // this call lends its own logging state from the slot, so the route passes it no pre-call state
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let taken = self
            .logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let mut lent = Lent {
            slot: &self.logging,
            state: taken,
        };
        let Some(state) = lent.state.as_mut() else {
            return Err(MessagesCallError::Context(Context {
                status: LENT,
                message: "the call's logging state is already lent to the SDK call".to_owned(),
            }));
        };
        Box::pin(self.sdk_call.answer(data, state, self.entry))
            .await
            .map_err(|class| sdk_failure(&class))
    }
}

// class_failure with the status a plain Exception lacks left out, so the handler's 500 fallback reports it
pub(super) fn sdk_failure(class: &ErrorClass) -> MessagesCallError {
    let mut error = class_failure(class);
    if let MessagesCallError::Call(failure) = &mut error {
        failure.status = class_status(class);
    }
    error
}
