use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamJobKind, StreamLoggingJob, StreamLoggingQueue, StreamWork,
};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_logging::worker::Admission;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use tokio::sync::oneshot;

use super::super::request_prep::types::ProxyHooks;
use super::errors::failure_cause;
use super::reply::json_map_of;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::input::PassThroughResponseBody;
use betterlite_server_passthrough::pass_through_logging::success_completion::completion::PassThroughSuccessCompletion;
use betterlite_server_passthrough::pass_through_logging::success_completion::exchange::UpstreamExchange;
use betterlite_server_passthrough::pass_through_logging::success_completion::input::CompletionInput;
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use betterlite_server_passthrough::passthrough::error_relay::{
    PassthroughFailureHook, PassthroughHookError,
};

// B3610's failure hook port on the pass-through hooks, with the typed exceptions mapped back
pub(super) struct HandlerFailureHook<'call> {
    pub(super) hooks: &'call dyn ProxyHooks,
    pub(super) auth: &'call UserAPIKeyAuth,
}

#[async_trait]
impl PassthroughFailureHook for HandlerFailureHook<'_> {
    async fn post_call_failure_hook(
        &self,
        _user_api_key_dict: &PrincipalFacts,
        original_exception: &ProxyHookError,
        request_data: &mut RequestData,
    ) -> Result<(), PassthroughHookError> {
        let payload = json_map_of(request_data).unwrap_or_else(|error| {
            tracing::warn!(%error, "the pass-through failure payload could not be read");
            JsonMap::new()
        });
        let cause = failure_cause(original_exception);
        self.hooks
            .post_call_failure_hook(self.auth, &cause, payload, None)
            .map_err(|_error| PassthroughHookError)
    }
}

// pass_through_async_success_handler's arguments, owned so the queued job can outlive the reply
pub(super) struct SuccessJob {
    pub(super) completion: Arc<PassThroughSuccessCompletion>,
    pub(super) logging_obj: Arc<StreamLoggingObject>,
    pub(super) call_log: LoggingState,
    pub(super) exchange: UpstreamExchange,
    pub(super) response_body: Option<PassThroughResponseBody>,
    pub(super) url_route: String,
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) end_time: DateTime<FixedOffset>,
    pub(super) request_body: JsonMap,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) state: PassThroughRequestState,
    pub(super) kwargs: PassThroughLoggingKwargs,
}

impl SuccessJob {
    // the reservation bind gates the completion, the way B3607's relay job waits for it too
    pub(super) fn work(self, wait: oneshot::Receiver<()>) -> StreamWork {
        Box::pin(async move {
            if wait.await.is_err() {
                return;
            }
            let mut call_log = self.call_log;
            let mut state = self.state;
            let input = CompletionInput {
                logging_obj: Arc::clone(&self.logging_obj),
                call_log: &mut call_log,
                upstream: &self.exchange,
                response_body: self.response_body,
                url_route: &self.url_route,
                result: "",
                start_time: self.start_time,
                end_time: self.end_time,
                cache_hit: false,
                request_body: self.request_body,
                custom_llm_provider: self.custom_llm_provider.as_deref(),
                state: &mut state,
                kwargs: self.kwargs,
            };
            if let Err(error) = self.completion.complete(input).await {
                tracing::error!(%error, "the pass-through success handler failed");
            }
        })
    }
}

// GLOBAL_LOGGING_WORKER.ensure_initialized_and_enqueue followed by the reservation bind
pub(super) fn enqueue_success(
    job: SuccessJob,
    worker: &dyn StreamLoggingQueue,
    binder: &dyn ReservationBinder,
) {
    let logging_obj = Arc::clone(&job.logging_obj);
    let (release, wait) = oneshot::channel();
    let admission = worker.submit(StreamLoggingJob {
        kind: StreamJobKind::Success,
        work: job.work(wait),
    });
    if let Admission::Rejected(reason) = admission {
        tracing::error!("Error scheduling pass-through logging: {reason:?}");
        return;
    }
    logging_obj.edit(&mut |state| binder.bind(&mut state.litellm_params));
    if release.send(()).is_err() {
        tracing::error!("The queued pass-through success job stopped before reservation binding");
    }
}
