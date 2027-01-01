use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_types::RouterCallTypes;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::router_routing::routed;
use crate::app::inference::vector_files::calls::{CheckedDestination, FileRoute, destination};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};

// route_request's direct branch, getattr(litellm, route_type)(**data): the table's executor for the call type runs the SDK function under its @client wrapper and update_response_metadata
pub(super) struct VectorFileDirect {
    pub(super) route: FileRoute,
    pub(super) call_types: Arc<RouterCallTypes>,
    // the --api_base flag, which the pre-call step copies into the data, so that value is the operator's and not a caller's URL
    pub(super) cli_base: Option<String>,
}

#[async_trait]
impl MessagesDispatch for VectorFileDirect {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let args: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        let route_type = <&'static str>::from(self.route);
        let executor = self
            .call_types
            .executors
            .executor(route_type)
            .map_err(generic_failure)?;
        // the destination check rejects any api_base on the request, so the flag's value is left out of the check and the answer handed on
        let trusted = self
            .cli_base
            .as_deref()
            .is_some_and(|base| text(&args, "api_base") == Some(base));
        let mut checked = None;
        if trusted {
            let mut probe = args.clone();
            probe.shift_remove("api_base");
            let hint = destination::resolve(self.route, &probe).map_err(generic_failure)?;
            checked = Some(Context::current_with_value(CheckedDestination(hint)));
        }
        let request = GenericRequest {
            call_type: route_type.to_owned(),
            args,
            logging: logging.map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: None,
        };
        let outcome = match checked {
            Some(context) => Box::pin(executor.call(request).with_context(context)).await,
            None => Box::pin(executor.call(request)).await,
        }
        .map_err(generic_failure)?;
        routed(outcome)
    }
}
