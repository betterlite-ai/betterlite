use crate::app::inference::google_interactions::headers::response_headers;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;

use crate::api::interaction_routes::Operation;
use crate::api::interaction_routes::reply::Answer;
use crate::app::inference::google_interactions::SharedCalls;
use crate::app::inference::google_interactions::lend::{Lend, fresh_logging};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::class_failure;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::shared_stream::call::SharedSource;

pub(super) struct InteractionDirect {
    pub(super) operation: Operation,
    pub(super) calls: SharedCalls,
    pub(super) caller: Arc<UserAPIKeyAuth>,
}

#[async_trait]
impl MessagesDispatch for InteractionDirect {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let call_type = <&'static str>::from(self.operation.route());
        let args: RequestMap = converted(data.clone()).map_err(|class| class_failure(&class))?;
        let stand_in = fresh_logging(&self.calls.resources.server, call_type, &args)
            .map_err(|class| class_failure(&class))?;
        let lend = Lend {
            slot: logging.as_deref(),
            stand_in,
        };
        let answer = self
            .calls
            .call(self.operation, data, lend, Some(Arc::clone(&self.caller)))
            .await
            .map_err(|failure| {
                let mut raised = class_failure(&failure.class());
                if let (MessagesCallError::Call(call), Some(headers)) =
                    (&mut raised, response_headers(&failure))
                {
                    call.provider_headers = Some(Box::new(headers));
                }
                raised
            })?;
        Ok(match answer {
            Answer::Json { body, hidden } => MessagesOutcome::Message { body, hidden },
            Answer::Stream { items, hidden, .. } => MessagesOutcome::Stream {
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
