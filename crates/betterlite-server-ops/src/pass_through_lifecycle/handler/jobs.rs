use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_logging::passthrough_stream_lifecycle::ports::{StreamLoggingQueue, StreamWork};
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tokio::sync::oneshot;

pub(super) use super::super::request_prep::logging::SuccessJob;
use super::super::request_prep::logging::{SuccessQueueError, submit_success};
use super::super::request_prep::types::ProxyHooks;
use super::errors::failure_cause;
use super::reply::json_map_of;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_passthrough::pass_through_logging::success_completion::input::CompletionInput;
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

impl SuccessJob {
    // the reservation bind gates the completion, the way B3607's relay job waits for it too
    pub(crate) fn work(self, wait: oneshot::Receiver<()>) -> StreamWork {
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

// a pass-through reply goes out whether or not its success job was queued
pub(super) fn enqueue_success(
    job: SuccessJob,
    worker: &dyn StreamLoggingQueue,
    binder: &dyn ReservationBinder,
) {
    match submit_success(job, worker, binder) {
        Ok(()) => {}
        Err(SuccessQueueError::Rejected(reason)) => {
            tracing::error!("Error scheduling pass-through logging: {reason:?}");
        }
        Err(SuccessQueueError::Unbound) => {
            tracing::error!(
                "The queued pass-through success job stopped before reservation binding"
            );
        }
    }
}
