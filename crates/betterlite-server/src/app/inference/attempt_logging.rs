pub(crate) mod tests;

use std::sync::Arc;

use betterlite_error::error::{ErrorClass, class_message};
use betterlite_logging::logging_failure::{FailureClock as _, FailureReport};
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::updates::update_environment_variables;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::function_setup::environment::setup_environment;
use betterlite_sdk::call_wrapper::error::{class_name, class_status, field_error, plain_error};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

use crate::app::inference::failure_logging::FailureExit;

// the @client wrapper's two steps around one router attempt, over the one failure exit the router assembly builds
pub struct AttemptLogging {
    pub(crate) exit: Arc<FailureExit>,
}

impl AttemptLogging {
    // main.py's update_environment_variables on the passed logging object, with the model_info and api_base the router wrote; answers the wrapper's start_time
    pub(crate) fn stamp(
        &self,
        handle: &LoggingHandle,
        request: &RequestMap,
    ) -> Result<DateTime<FixedOffset>, ErrorClass> {
        let started = self.exit.runtime.clock.now();
        let Some(Json::Text(model)) = request.get("model") else {
            return Err(field_error("model", "a string").class);
        };
        let mut environment = setup_environment(model.clone(), request);
        for key in ["model_info", "api_base"] {
            if let Some(value) = request.get(key) {
                environment
                    .litellm_params
                    .insert(key.to_owned(), value.clone());
            }
        }
        let mut state = handle
            .state
            .lock()
            .map_err(|poisoned| plain_error(&poisoned.to_string()))?;
        update_environment_variables(&mut state, &environment.litellm_params, environment.update)
            .map(|()| started)
            .map_err(|error| plain_error(&error.to_string()))
    }

    // the wrapper's except branch before the router retries, with the provider headers exception_type put on the exception; should_run_logging keeps it to the first failed attempt on the object
    pub(crate) async fn failed(
        &self,
        handle: &LoggingHandle,
        class: &ErrorClass,
        headers: Option<&ResponseHeaders>,
        started: DateTime<FixedOffset>,
    ) {
        let mut exception =
            failure_facts(class_name(class), class_message(class), class_status(class));
        exception.litellm_response_headers = headers.map(IndexMap::from);
        let report = FailureReport {
            exception: Arc::new(exception),
            traceback: String::new(),
            start_time: Some(started),
            end_time: Some(self.exit.runtime.clock.now()),
        };
        self.exit.log_call(&handle.state, report).await;
    }
}
