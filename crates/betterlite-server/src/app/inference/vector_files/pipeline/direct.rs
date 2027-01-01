use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_types::RouterCallTypes;

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::router_routing::routed;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};

// route_request's direct branch, getattr(litellm, route_type)(**data): the table's executor for the call type runs the SDK function under its @client wrapper and update_response_metadata
pub(super) struct VectorFileDirect {
    pub(super) route_type: &'static str,
    pub(super) call_types: Arc<RouterCallTypes>,
}

#[async_trait]
impl MessagesDispatch for VectorFileDirect {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let args: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let executor = self
            .call_types
            .executors
            .executor(self.route_type)
            .map_err(generic_failure)?;
        let request = GenericRequest {
            call_type: self.route_type.to_owned(),
            args,
            logging: logging.map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: None,
        };
        let outcome = Box::pin(executor.call(request))
            .await
            .map_err(generic_failure)?;
        routed(outcome)
    }
}
