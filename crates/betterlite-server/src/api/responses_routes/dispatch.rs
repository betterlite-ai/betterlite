use super::processing::text;
use super::provider::Provider;
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::responses_create::{
    call::ResponsesCreateCall,
    error::{CreateError, InterceptionCause, InterceptionError, RoundError},
};
use betterlite_core::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use betterlite_core::api::responses_create_http::error::CreateError as HttpError;
use betterlite_core::api::responses_file_search_loop::error::FileSearchLoopError;
use betterlite_core::api::responses_mcp_dispatch::error::ResponsesMcpDispatchError;
use betterlite_core::dispatch::{
    Dispatch, NoRules, error::DispatchError, log::TracingCallLog, responses,
};
use betterlite_core::operation::responses::{
    ResponsesCall, ResponsesFailure, ResponsesRequest, ResponsesResult,
};
use betterlite_error::error::{ErrorClass, ErrorContext, details::ApiDetails};
use betterlite_logging::logging_pre_post::{
    context::LogContext,
    env::{DebugSettings, GlobalFlags, PrePostEnv, TracingSink},
};
use betterlite_logging::{logging_privacy::request::Decision, logging_state::LoggingState};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use chrono::{DateTime, FixedOffset};
use std::mem::swap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::SystemTime;

struct Pipeline {
    provider: Provider,
    logging: Mutex<Option<LoggingState>>,
    shared: Option<Arc<Mutex<LoggingState>>>,
    rejection: OnceLock<(ErrorClass, Option<ResponseHeaders>)>,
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
        let server = &self.pipeline.provider.server;
        let context = CallContext::start(CallInputs {
            now: || SystemTime::from(server.shared.gateway_requests.clock.utc_now()),
            id: server.executor.next_id,
            deadline: None,
            privacy: false,
        });
        responses::execute(request, &context).await
    }

    pub(super) fn raised(&self, error: &DispatchError) -> GenericError {
        if let Some((class, headers)) = self.pipeline.rejection.get() {
            let raised = GenericError::from(class.clone());
            return match headers {
                Some(values) => raised.with_response_headers(values.clone()),
                None => raised,
            };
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
struct AttemptLog<'call>(LoggingState, Option<&'call Mutex<LoggingState>>);

impl Drop for AttemptLog<'_> {
    fn drop(&mut self) {
        if let Some(shared) = self.1 {
            let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
            swap(&mut self.0, &mut state);
        }
    }
}

#[async_trait]
impl ResponsesCall for Pipeline {
    async fn create(
        &self,
        call: &ResponsesCreateCall,
    ) -> Result<ResponsesResult, ResponsesFailure> {
        let mut logging = self
            .logging
            .lock()
            .map_err(|error| failure(error.to_string()))?
            .take()
            .ok_or_else(|| failure(String::from("Responses call already consumed")))?;
        if let Some(shared) = &self.shared {
            let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
            swap(&mut logging, &mut state);
        }
        let mut held = AttemptLog(logging, self.shared.as_deref());
        let env = environment(&self.provider.server, held.0.start_time);
        let mut log = LogContext {
            state: &mut held.0,
            env: &env,
        };
        let answered = Box::pin(self.provider.invoke(call, &mut log)).await;
        answered.map_err(|error| self.error(&error))
    }
}

pub(super) fn environment(server: &ServerState, now: DateTime<FixedOffset>) -> PrePostEnv<'_> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &server.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now,
    }
}

impl Pipeline {
    fn error(&self, error: &AsyncCreateError) -> ResponsesFailure {
        self.keep_rejection(error);
        if let AsyncCreateCause::Create(CreateError::Interception(cause)) = error.cause.as_ref() {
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
            if let Some(rejection) = model_rejection(cause) {
                self.keep_model_rejection(error, &rejection);
                return rejection;
            }
        }
        let projected = error.sdk_failure(&self.provider.server.executor.redactor);
        ResponsesFailure {
            status: projected.status,
            message: projected.message,
            error_type: projected.kind,
            param: projected.param,
            code: projected.code,
            not_built: None,
        }
    }

    fn keep_model_rejection(&self, error: &AsyncCreateError, rejection: &ResponsesFailure) {
        // Classifying a nested rejection by status again would replace its wire type and param.
        let context = ErrorContext {
            message: rejection.message.clone(),
            model: Some(error.model.clone()),
            provider: Some(error.provider.clone()),
            max_retries: None,
            num_retries: None,
            body_type: rejection.error_type.clone(),
            body_param: rejection.param.clone(),
            body_code: rejection.code.clone(),
        };
        let class = ErrorClass::Api(Box::new(ApiDetails {
            context,
            status: rejection.status,
        }));
        let _previous = self.rejection.set((class, None));
    }

    fn keep_rejection(&self, error: &AsyncCreateError) {
        if let AsyncCreateCause::Create(
            cause @ CreateError::Request(HttpError::Provider(failure)),
        ) = error.cause.as_ref()
        {
            let headers = failure.headers.iter().filter_map(|(name, value)| {
                text(Some(value)).map(|item| (name.clone(), item.to_owned()))
            });
            let class = cause.error_class(
                &error.provider,
                &error.model,
                &self.provider.server.executor.redactor,
            );
            let _previous = self.rejection.set((class, Some(headers.collect())));
        }
    }
}

// Both model calls have already classified and redacted the provider exception.
pub(super) fn model_rejection(error: &InterceptionError) -> Option<ResponsesFailure> {
    let InterceptionCause::Dispatch(ResponsesMcpDispatchError::FileSearch(
        FileSearchLoopError::FirstCall(round) | FileSearchLoopError::FollowUp(round),
    )) = error.source.as_deref()?
    else {
        return None;
    };
    let RoundError::Dispatch(DispatchError::Rejected {
        status,
        error_type,
        param,
        code,
        message,
    }) = round
    else {
        return None;
    };
    Some(ResponsesFailure {
        status: *status,
        error_type: Some(error_type.clone()).filter(|kind| !kind.is_empty()),
        param: param.clone(),
        code: Some(code.clone()),
        message: message.clone(),
        not_built: None,
    })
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
