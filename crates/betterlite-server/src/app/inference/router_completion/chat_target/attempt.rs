use std::sync::Arc;

use betterlite_logging::logging_failure::FailureClock;
use betterlite_models::decisions::Json;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;

use super::own_attempt::OwnAttempt;
use super::{Leg, LoggedTarget, sdk};
use crate::app::inference::attempt_logging::AttemptLogging;
use crate::app::inference::completion_target::targets::{Attempt, DeploymentPick as _};
use crate::app::inference::default_keys::{AttemptCall, attempt_deployment};
use crate::app::inference::prompt_runtime::sdk::prompt_context;
use crate::app::inference::router_completion::deadlines::record_deadline;
use crate::app::inference::router_routing::user_config::cache;
use crate::app::inference::sdk_hooks::{SdkHooks, chat::GatewayContinuation};
use opentelemetry::context::FutureExt as _;

impl LoggedTarget {
    pub(super) async fn attempt(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let routed = model_info_id(&request).is_some();
        let own = if logging.is_none() && routed {
            OwnAttempt::open(&self.server, &request, self.now)
        } else {
            None
        };
        let selected = logging.or(own.as_ref().map(|opened| &opened.handle));
        let context = prompt_context(&self.server, selected);
        let Some(handle) = selected else {
            return self
                .unlogged(request, routed, attempt)
                .with_context(context)
                .await;
        };
        let runtime = Arc::clone(&self.failure.runtime);
        let clock: Arc<dyn FailureClock> = runtime;
        if !routed {
            return self
                .picker
                .invoke(request, Some((handle, clock)), attempt)
                .with_context(context)
                .await;
        }
        let outcome = Box::pin(self.logged_attempt(request, handle, attempt, clock))
            .with_context(context)
            .await;
        if let (Some(opened), Ok(reply)) = (&own, &outcome)
            && !matches!(reply, CallOutcome::ChatStream(chat) if chat.model_response == Json::Null)
        {
            let replay = cache::buffered_hit(reply, &opened.handle);
            opened.served(replay.as_ref().unwrap_or(reply));
        }
        outcome
    }

    async fn unlogged(
        &self,
        request: RequestMap,
        routed: bool,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        if routed {
            return Box::pin(self.dispatch(request, None, attempt)).await;
        }
        self.picker.invoke(request, None, attempt).await
    }

    pub(in crate::app::inference::router_completion) async fn logged_attempt(
        &self,
        mut request: RequestMap,
        handle: &LoggingHandle,
        attempt: Attempt,
        clock: Arc<dyn FailureClock>,
    ) -> Result<CallOutcome, CallError> {
        let attempts = AttemptLogging {
            exit: Arc::clone(&self.failure),
        };
        let asynchronous = matches!(self.picker.leg, Leg::Async);
        request.insert("acompletion".to_owned(), Json::Bool(asynchronous));
        record_deadline(handle, &request)?;
        let started = attempts.stamp(handle, &request, None)?;
        self.input.log_pre_api_call(&request);
        let outcome = Box::pin(self.dispatch(request, Some((handle, clock)), attempt)).await;
        if let Err(error) = &outcome {
            let headers = error.response_headers.as_deref();
            attempts
                .failed(handle, &error.class, headers, started)
                .await;
        }
        outcome
    }

    async fn dispatch(
        &self,
        request: RequestMap,
        log: Option<(&LoggingHandle, Arc<dyn FailureClock>)>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let (ready, arguments) =
            attempt_deployment(&self.picker, request, AttemptCall::Completion).await?;
        let deployment = ready.pick(&arguments)?;
        if matches!(ready.leg, Leg::Blocking) {
            return sdk::dispatch(&ready, arguments, log, attempt, deployment).await;
        }
        let hooks = SdkHooks::snapshot(&self.callbacks, &self.failure.proxy_logging)
            .map_err(|error| plain_error(&error.to_string()))?;
        let (logging, clock) = log.unzip();
        let gateway = GatewayContinuation {
            target: ready,
            hooks,
            deployment,
            logging: logging.cloned(),
            clock,
        };
        let modified = gateway.pre_call(&arguments).await?;
        Box::pin(cache::send(&gateway, modified, attempt, self.now)).await
    }
}
