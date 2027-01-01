use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;

use crate::api::interaction_routes::processing::Operation;
use crate::app::inference::google_interactions::SharedCalls;
use crate::app::inference::google_interactions::stream::Answer;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::spend::budget::InteractionRelease;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::shared_stream::call::SharedSource;

// route_request's direct branch, getattr(litellm, route_type)(**data): this call's own SDK function over the logging state the pre-call step made
pub(super) struct InteractionDirect {
    pub(super) operation: Operation,
    pub(super) calls: SharedCalls,
    pub(super) release: InteractionRelease,
    pub(super) caller: Arc<UserAPIKeyAuth>,
    // taken by the one attempt that reaches the SDK function
    pub(super) logging: Arc<Mutex<Option<LoggingState>>>,
}

#[async_trait]
impl MessagesDispatch for InteractionDirect {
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
        let Some(logging) = taken else {
            return Err(class_failure(&plain_error(
                "the interaction call already ran on this request's logging state",
            )));
        };
        let answer = self
            .calls
            .call(
                self.operation,
                data,
                logging,
                self.release.clone(),
                Some(Arc::clone(&self.caller)),
            )
            .await
            .map_err(|failure| class_failure(&failure.class()))?;
        Ok(match answer {
            Answer::Json { body, hidden } => MessagesOutcome::Message { body, hidden },
            Answer::Stream { items, hidden } => MessagesOutcome::Stream {
                source: SharedSource {
                    items,
                    snapshot: None,
                    buffered: None,
                },
                hidden,
            },
        })
    }
}
