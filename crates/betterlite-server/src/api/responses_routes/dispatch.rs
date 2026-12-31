use super::provider::Provider;
use crate::app::inference::sdk_hooks::messages::status_class;
use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::responses_create::{call::ResponsesCreateCall, error::CreateError};
use betterlite_core::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use betterlite_core::api::responses_create_http::error::CreateError as HttpError;
use betterlite_core::api::responses_routes::interception::refusal_entry;
use betterlite_core::dispatch::{
    Dispatch, NoRules, error::DispatchError, log::TracingCallLog, responses,
};
use betterlite_core::operation::responses::{
    ResponsesCall, ResponsesFailure, ResponsesRequest, ResponsesResult,
};
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_pre_post::{
    context::LogContext,
    env::{DebugSettings, GlobalFlags, PrePostEnv, TracingSink},
};
use betterlite_logging::{logging_privacy::request::Decision, logging_state::LoggingState};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use std::mem::swap;
use std::sync::OnceLock;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;
use uuid::Uuid;

struct Pipeline {
    provider: Provider,
    logging: Mutex<Option<LoggingState>>,
    shared: Option<Arc<Mutex<LoggingState>>>,
    rejection: OnceLock<(ErrorClass, ResponseHeaders)>,
}

// one create through the core dispatch, and the request's logging state the pipeline hands back after it
pub(super) struct Dispatched {
    pipeline: Arc<Pipeline>,
    call_id: String,
}

impl Dispatched {
    pub(super) fn new(
        provider: Provider,
        logging: LoggingState,
        shared: Option<Arc<Mutex<LoggingState>>>,
    ) -> Self {
        let call_id = logging.litellm_call_id.clone();
        let pipeline = Arc::new(Pipeline {
            provider,
            logging: Mutex::new(Some(logging)),
            shared,
            rejection: OnceLock::new(),
        });
        Self { pipeline, call_id }
    }

    pub(super) async fn execute(
        &self,
        call: ResponsesCreateCall,
    ) -> Result<ResponsesResult, DispatchError> {
        let dispatch = Arc::new(Dispatch::new(
            Vec::new(),
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        ));
        let request = ResponsesRequest {
            call_id: self.call_id.clone(),
            dispatch,
            call: Box::new(call),
            calls: Arc::<Pipeline>::clone(&self.pipeline),
        };
        let context = CallContext::start(CallInputs {
            now: SystemTime::now,
            id: Uuid::new_v4,
            deadline: None,
            privacy: false,
        });
        responses::execute(request, &context).await
    }

    pub(super) fn raised(&self, error: &DispatchError) -> GenericError {
        if let Some((class, headers)) = self.pipeline.rejection.get() {
            return GenericError::from(class.clone()).with_response_headers(headers.clone());
        }
        if let DispatchError::Rejected {
            status, message, ..
        } = error
            && let Some(class) = status_class(*status, message)
        {
            return GenericError::from(class);
        }
        GenericError::from(plain_error(&error.to_string()))
    }
}

// LogContext needs an exclusive reference during I/O. Return the state to the router even if the attempt is cancelled.
struct AttemptLog<'call> {
    state: LoggingState,
    shared: Option<&'call Mutex<LoggingState>>,
}

impl Drop for AttemptLog<'_> {
    fn drop(&mut self) {
        if let Some(shared) = self.shared {
            swap(
                &mut self.state,
                &mut shared.lock().unwrap_or_else(PoisonError::into_inner),
            );
        }
    }
}

#[async_trait]
impl ResponsesCall for Pipeline {
    async fn create(
        &self,
        call: &ResponsesCreateCall,
    ) -> Result<ResponsesResult, ResponsesFailure> {
        let mut logging = self.attempt_log()?;
        let env = PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.provider.server.executor.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: logging.state.start_time,
        };
        let mut log = LogContext {
            state: &mut logging.state,
            env: &env,
        };
        let answered = Box::pin(self.provider.invoke(call, &mut log)).await;
        answered.map_err(|error| self.error(&error))
    }
}

impl Pipeline {
    fn attempt_log(&self) -> Result<AttemptLog<'_>, ResponsesFailure> {
        let state = self
            .logging
            .lock()
            .map_err(|error| failure(error.to_string()))?
            .take()
            .ok_or_else(|| failure(String::from("Responses call already consumed")))?;
        let mut logging = AttemptLog {
            state,
            shared: self.shared.as_deref(),
        };
        if let Some(shared) = logging.shared {
            swap(
                &mut logging.state,
                &mut shared.lock().unwrap_or_else(PoisonError::into_inner),
            );
        }
        Ok(logging)
    }

    fn error(&self, error: &AsyncCreateError) -> ResponsesFailure {
        self.keep_rejection(error);
        let projected = error.sdk_failure(&self.provider.server.executor.redactor);
        let not_built = if let AsyncCreateCause::Create(CreateError::Interception(cause)) =
            error.cause.as_ref()
        {
            if let Some(detail) = cause.discovery_denial() {
                return ResponsesFailure {
                    status: 403,
                    error_type: Some("permission_error".to_owned()),
                    param: None,
                    code: Some("403".to_owned()),
                    message: detail.to_owned(),
                    not_built: None,
                };
            }
            refusal_entry(cause)
        } else {
            None
        };
        ResponsesFailure {
            status: projected.status,
            message: projected.message,
            error_type: projected.kind,
            param: projected.param,
            code: projected.code,
            not_built,
        }
    }

    fn keep_rejection(&self, error: &AsyncCreateError) {
        if let AsyncCreateCause::Create(
            cause @ CreateError::Request(HttpError::Provider(failure)),
        ) = error.cause.as_ref()
        {
            let headers = failure.headers.iter().filter_map(|(name, value)| {
                if let Json::Text(text) = value {
                    Some((name.clone(), text.clone()))
                } else {
                    None
                }
            });
            let class = cause.error_class(
                &error.provider,
                &error.model,
                &self.provider.server.executor.redactor,
            );
            let _previous = self.rejection.set((class, headers.collect()));
        }
    }
}

const fn failure(message: String) -> ResponsesFailure {
    ResponsesFailure {
        status: 500,
        message,
        error_type: None,
        param: None,
        code: None,
        not_built: None,
    }
}
