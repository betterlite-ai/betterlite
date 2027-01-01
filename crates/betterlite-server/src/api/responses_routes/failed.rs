use std::sync::{Arc, Mutex, PoisonError};

use crate::app::inference::sdk_hooks::messages::status_class;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, ErrorContext, details::ApiDetails};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;

use super::handler::CreateState;
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::api::llm_api_exception::logged_model_id;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, handle_llm_api_exception,
};
use crate::api::responses_read_routes::error::{failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::app::inference::failure_logging::{FailureExit, route_exit};
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::messages_call::MessagesCallError;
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
    pub(super) async fn call_failed(
        &self,
        error: MessagesCallError,
        failed: FailedCreate<'_>,
    ) -> Response {
        let status = error.status();
        let failure = LlmApiFailure::from(RouteCallError {
            route_type: CALL_TYPE,
            error,
        });
        if self.polled {
            if let LlmApiFailure::Other(plain) = &failure {
                return polled_failure(status, plain, failed.call_id);
            }
            return failure_response(
                &ProviderFailure::status(status, failure.to_string()),
                Some(failed.call_id),
            );
        }
        Box::pin(self.route_step(failure, failed)).await
    }

    // _handle_llm_api_exception over the request data, with the request's state as the failure hook's logging object when it has one
    async fn route_step(&self, failure: LlmApiFailure, failed: FailedCreate<'_>) -> Response {
        let server = &self.server;
        let model_id = failed.logging.and_then(|state| {
            logged_model_id(&state.lock().unwrap_or_else(PoisonError::into_inner))
        });
        let call = FailureCall {
            key: failed.key,
            data: failed.data.clone(),
            call_id: Some(failed.call_id),
            model_id: model_id.as_deref(),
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
pub(super) fn raised_failure(error: DispatchError) -> ErrorClass {
    let (status, message, error_type, param) = if let DispatchError::Rejected {
        status,
        error_type,
        param,
        message,
        ..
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
    // File-search model rounds have already supplied their wire type and param.
    if error_type.is_none()
        && param.is_none()
        && let Some(class) = status_class(status, &message)
    {
        return class;
    }
    let context = ErrorContext {
        message,
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: error_type,
        body_param: param,
        body_code: None,
    };
    ErrorClass::Api(Box::new(ApiDetails { context, status }))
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
