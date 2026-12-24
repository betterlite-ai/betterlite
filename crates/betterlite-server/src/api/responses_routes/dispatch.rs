use super::chat::BridgedReply;
use super::provider::Provider;
use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::responses_create::{call::ResponsesCreateCall, error::CreateError};
use betterlite_core::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use betterlite_core::api::responses_routes::interception::refusal_entry;
use betterlite_core::dispatch::{
    Dispatch, NoRules, error::DispatchError, log::TracingCallLog, responses,
};
use betterlite_core::operation::responses::{
    ResponsesCall, ResponsesFailure, ResponsesRequest, ResponsesResult,
};
use betterlite_logging::logging_pre_post::{
    context::LogContext,
    env::{DebugSettings, GlobalFlags, PrePostEnv, TracingSink},
};
use betterlite_logging::{logging_privacy::request::Decision, logging_state::LoggingState};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;
use uuid::Uuid;

struct Pipeline {
    provider: Provider,
    logging: Mutex<Option<LoggingState>>,
}

// the call's answer beside the request's logging state the pipeline hands back, and the chat answer a bridged call recorded
pub(super) struct Called {
    pub(super) result: Result<ResponsesResult, DispatchError>,
    // None only when the pipeline kept the state, which no path does
    pub(super) logging: Option<LoggingState>,
    pub(super) bridged: BridgedReply,
}

pub(super) async fn execute(
    provider: Provider,
    call: ResponsesCreateCall,
    logging: LoggingState,
) -> Called {
    let dispatch = Arc::new(Dispatch::new(
        Vec::new(),
        Arc::new(NoRules),
        Arc::new(TracingCallLog),
    ));
    let call_id = logging.litellm_call_id.clone();
    let pipeline = Arc::new(Pipeline {
        provider,
        logging: Mutex::new(Some(logging)),
    });
    let request = ResponsesRequest {
        call_id,
        dispatch,
        call: Box::new(call),
        calls: Arc::<Pipeline>::clone(&pipeline),
    };
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    let result = responses::execute(request, &context).await;
    let returned = pipeline
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    Called {
        result,
        logging: returned,
        bridged: Arc::clone(&pipeline.provider.bridged),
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
        let answered = self.provider.invoke(call, &mut log).await;
        // the route's exits log on this state after the call, a failed call's included
        *self.logging.lock().unwrap_or_else(PoisonError::into_inner) = Some(logging);
        answered.map_err(|error| self.error(&error))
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
