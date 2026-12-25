use std::sync::{Arc, Mutex};

use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::envelope::WireField;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;
use chrono::Utc;

use super::handler::CreateState;
use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, handle_llm_api_exception,
};
use crate::api::responses_read_routes::error::{failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::app::inference::failure_logging::{FailureExit, call_exception, route_exit};
use crate::pre_call::failure::PreCallError;
use crate::routes::chat::call_hooks::failure::{exception_response, failure_call_id};
use crate::state::ServerState;

// the create handler's except branches: B10353's exit, the server whose settings shape the answer, and whether a polling worker runs the create
pub(super) struct CreateExit {
    pub(super) exit: Arc<FailureExit>,
    pub(super) server: Arc<ServerState>,
    pub(super) polled: bool,
}

// what the create held when it raised; a pre-call error raises before the request has a logging object
#[derive(Clone, Copy)]
pub(super) struct FailedCreate<'call> {
    pub(super) logging: Option<&'call Arc<Mutex<LoggingState>>>,
    pub(super) key: &'call UserAPIKeyAuth,
    pub(super) data: &'call Object,
    pub(super) call_id: &'call str,
}

impl CreateExit {
    // the wrapper logs the failed call on the request's state; a polling worker's task then only records it, the handler runs _handle_llm_api_exception
    pub(super) async fn call_failed(
        &self,
        error: DispatchError,
        failed: FailedCreate<'_>,
    ) -> Response {
        let (status, plain) = raised_failure(error);
        if let Some(state) = failed.logging {
            let report = FailureReport {
                exception: Arc::new(call_exception(&plain.message, Some(status), &[])),
                traceback: String::new(),
                start_time: None,
                end_time: Some(Utc::now().fixed_offset()),
            };
            self.exit.log_call(state, report).await;
        }
        if self.polled {
            return polled_failure(status, &plain, failed.call_id);
        }
        let failure = LlmApiFailure::Other(Box::new(plain));
        Box::pin(self.route_step(failure, failed)).await
    }

    // _handle_llm_api_exception over the request data, with the request's state as the failure hook's logging object when it has one
    async fn route_step(&self, failure: LlmApiFailure, failed: FailedCreate<'_>) -> Response {
        let server = &self.server;
        let call = FailureCall {
            key: failed.key,
            data: failed.data.clone(),
            call_id: Some(failed.call_id),
            model_id: None,
            version: None,
            redactor: &server.executor.redactor,
            notices: &server.proxy_diagnostics.notices,
            timing: server.config.sections.detailed_timing,
            logging: failed.logging.map(|state| self.exit.logging(state)),
        };
        let proxy_logging = &self.exit.proxy_logging;
        let answer = Box::pin(handle_llm_api_exception(failure, call, proxy_logging)).await;
        match answer {
            LlmApiAnswer::Proxy(exception) => {
                let sections = &server.config.sections;
                let include = sections.error_body_call_id.include_call_id_in_error_body;
                exception_response(&exception, Some(failed.call_id), include)
            }
            LlmApiAnswer::Status(status) => status.into_response(),
        }
    }
}

// a pre-call error runs the route step with no logging object, so the failure hook builds its own
pub(super) async fn pre_call_failed(
    state: &CreateState,
    error: PreCallError,
    key: &UserAPIKeyAuth,
) -> Response {
    let exit = match route_exit(&state.failures, &state.server).await {
        Ok(exit) => exit,
        Err(setup) => return internal(&setup.to_string()),
    };
    let route = CreateExit {
        exit,
        server: Arc::clone(&state.server),
        polled: false,
    };
    let call_id = failure_call_id(&error);
    let failed = FailedCreate {
        logging: None,
        key,
        data: &error.data,
        call_id: &call_id,
    };
    Box::pin(route.route_step(LlmApiFailure::from(error.failure), failed)).await
}

// the status and the attributes _handle_llm_api_exception reads off what the create raised
fn raised_failure(error: DispatchError) -> (u16, PlainFailure) {
    let (status, message, error_type, param) = if let DispatchError::Rejected {
        status,
        error_type,
        param,
        code: _,
        message,
    } = error
    {
        (
            status,
            message,
            Some(error_type).filter(|kind| !kind.is_empty()),
            param,
        )
    } else {
        (500_u16, error.to_string(), None, None)
    };
    let mut plain = PlainFailure::from(Raised {
        status: Some(status),
        message,
    });
    plain.error_type = error_type;
    plain.param = param;
    (status, plain)
}

// the polling worker only reads the status off this answer to record the failure
fn polled_failure(status: u16, plain: &PlainFailure, call_id: &str) -> Response {
    let mut failure = ProviderFailure::status(status, plain.message.clone());
    if let Some(kind) = &plain.error_type {
        failure.error_type = WireField::Text(kind.clone());
    }
    failure.param = plain.param.clone().map_or(WireField::Null, WireField::Text);
    failure_response(&failure, Some(call_id))
}
