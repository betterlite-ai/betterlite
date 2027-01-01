use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericOutcome;

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::router_routing::routed;
use crate::app::inference::vector_files::calls::{FileRoute, VectorFileCalls};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};

// route_request's direct branch, getattr(litellm, route_type)(**data), on the logging state the pre-call step built
pub(super) struct VectorFileDirect {
    pub(super) route: FileRoute,
    pub(super) calls: Arc<VectorFileCalls>,
}

#[async_trait]
impl MessagesDispatch for VectorFileDirect {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let args: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let handle = logging.map(|state| LoggingHandle {
            state,
            correlation: Arc::default(),
            deferred: Arc::default(),
        });
        let body = Box::pin(self.calls.call(self.route, &args, handle.as_ref()))
            .await
            .map_err(generic_failure)?;
        routed(GenericOutcome::Json(body))
    }
}
