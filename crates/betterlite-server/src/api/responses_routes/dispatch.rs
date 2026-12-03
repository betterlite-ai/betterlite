use super::provider::Provider;
use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::responses_create::{
    bridge::Created, call::ResponsesCreateCall, error::CreateError,
};
use betterlite_core::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use betterlite_core::api::responses_routes::interception::refusal_entry;
use betterlite_core::dispatch::{
    Dispatch, NoRules, error::DispatchError, log::TracingCallLog, responses,
};
use betterlite_core::operation::responses::{
    ResponsesAnswer, ResponsesCall, ResponsesFailure, ResponsesRequest,
};
use betterlite_logging::logging_pre_post::{
    context::LogContext,
    env::{DebugSettings, GlobalFlags, PrePostEnv, TracingSink},
};
use betterlite_logging::{logging_privacy::request::Decision, logging_state::LoggingState};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use uuid::Uuid;

struct Pipeline {
    provider: Provider,
    logging: Mutex<Option<LoggingState>>,
}

pub(super) async fn execute(
    provider: Provider,
    call: ResponsesCreateCall,
    logging: LoggingState,
) -> Result<ResponsesAnswer, DispatchError> {
    let dispatch = Arc::new(Dispatch::new(
        Vec::new(),
        Arc::new(NoRules),
        Arc::new(TracingCallLog),
    ));
    let request = ResponsesRequest {
        call_id: logging.litellm_call_id.clone(),
        dispatch,
        call,
        calls: Arc::new(Pipeline {
            provider,
            logging: Mutex::new(Some(logging)),
        }),
    };
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    responses::execute(request, &context).await
}

#[async_trait]
impl ResponsesCall for Pipeline {
    async fn create(
        &self,
        call: &ResponsesCreateCall,
    ) -> Result<ResponsesAnswer, ResponsesFailure> {
        let mut logging = self
            .logging
            .lock()
            .map_err(|error| failure(error.to_string()))?
            .take()
            .ok_or_else(|| failure(String::from("Responses call already consumed")))?;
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
            now: logging.start_time,
        };
        let mut log = LogContext {
            state: &mut logging,
            env: &env,
        };
        let result = self
            .provider
            .invoke(call, &mut log)
            .await
            .map_err(|error| self.error(&error))?;
        match result {
            Created::Responses(stamped) => Ok(ResponsesAnswer::Response {
                response: Box::new(stamped.response),
                hidden: stamped.hidden,
            }),
            Created::Raw(raw) => Ok(ResponsesAnswer::Raw(raw)),
            Created::Live(live) => Ok(ResponsesAnswer::Live(live)),
            Created::Synthetic(value) => Ok(ResponsesAnswer::Synthetic(value)),
            Created::Chat(_) => Err(failure(String::from("unexpected unadapted chat response"))),
        }
    }
}

impl Pipeline {
    fn error(&self, error: &AsyncCreateError) -> ResponsesFailure {
        let projected = error.sdk_failure(&self.provider.server.executor.redactor);
        let not_built = if let AsyncCreateCause::Create(CreateError::Interception(cause)) =
            error.cause.as_ref()
        {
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
}

fn failure(message: String) -> ResponsesFailure {
    ResponsesFailure {
        status: 500,
        message,
        error_type: None,
        param: None,
        code: None,
        not_built: None,
    }
}
