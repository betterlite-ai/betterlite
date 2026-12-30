pub(crate) mod deferred;
pub(crate) mod dispatch;
pub(crate) mod tests;
pub(crate) mod write_back;

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::events::claim_async_success_log;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use futures_util::future::BoxFuture;
use tokio_util::task::TaskTracker;

use self::dispatch::{SuccessEntry, spawn_success_dispatch};
use crate::proxy_logging::deferred_stream::post_call_guardrails_active;
use crate::proxy_logging::state::ProxyLogging;
use crate::server::ServerError;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

// what a route needs to log a served call's success: the handlers, the server's tracker and the callbacks the proxy defers for
#[derive(Clone)]
pub(crate) struct SuccessExit {
    pub(crate) handler: Arc<OwnedSuccessHandler>,
    pub(crate) tracker: TaskTracker,
    pub(crate) proxy_logging: Arc<ProxyLogging>,
}

// a call's own result and the moment it answered, kept apart from what the post-call hook later makes of the body
pub(crate) struct FullReply {
    pub(crate) result: SuccessResult,
    pub(crate) answered_at: DateTime<FixedOffset>,
}

// the result a chat call answered with, as the call's own JSON body, and the instant the call resolved
pub(crate) fn chat_reply(
    body: &[u8],
    answered_at: DateTime<FixedOffset>,
) -> Result<FullReply, serde_json::Error> {
    let result = SuccessResult::Chat(serde_json::from_slice::<Json>(body)?);
    Ok(FullReply {
        result,
        answered_at,
    })
}

impl SuccessExit {
    pub(crate) fn for_server(server: &Arc<ServerState>) -> Result<Self, ServerError> {
        let wiring = Slot::wiring(server)?;
        Ok(Self {
            handler: Arc::clone(&wiring.success),
            tracker: server.shared.http.tracker.clone(),
            proxy_logging: Arc::clone(&server.shared.proxy_logging),
        })
    }

    // a stepped call's exit, its deferral settled before the call as _process_llm_request does; a bare route logs nothing
    pub(crate) async fn for_step(
        server: &Arc<ServerState>,
        logging: Option<&Arc<Mutex<LoggingState>>>,
        streaming: bool,
    ) -> Result<Option<Self>, ServerError> {
        let Some(state) = logging else {
            return Ok(None);
        };
        let exit = Self::for_server(server)?;
        exit.defer_for_guardrails(state, streaming).await;
        Ok(Some(exit))
    }

    // _process_llm_request: a request that does not stream defers its async log while a post_call guardrail is registered
    pub(crate) async fn defer_for_guardrails(&self, state: &Mutex<LoggingState>, streaming: bool) {
        let defer = !streaming && post_call_guardrails_active(&self.proxy_logging).await;
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .deferred
            .defer_async_logging = defer;
    }

    // _dispatch_success_logging for a full reply: the first exit claims the request's async log, a later one stops
    pub(crate) fn log_full_reply(&self, state: &Arc<Mutex<LoggingState>>, reply: FullReply) {
        let start_time = {
            let mut locked = state.lock().unwrap_or_else(PoisonError::into_inner);
            if !claim_async_success_log(&mut locked) {
                return;
            }
            locked.start_time
        };
        let request = SuccessRequest {
            cache_hit: cache_hit(&reply.result),
            result: reply.result,
            start_time: Some(start_time),
            end_time: Some(reply.answered_at),
            prefer_async_handlers: true,
            standard_logging_object: None,
            guardrail_snapshot: None,
        };
        match spawn_success_dispatch(
            &self.handler,
            &self.tracker,
            Arc::clone(state),
            request,
            SuccessEntry::Dispatch,
        ) {
            Ok(task) => drop(task),
            Err(error) => tracing::error!(%error, "the success log was not queued"),
        }
    }

    // wrapper_async logs when the call answers; a deferring request logs after the post-call hook returned Ok, and a failed hook drops the log
    pub(crate) fn log_around_hook<'call, Answer, Refusal, PostCall>(
        &'call self,
        state: &'call Arc<Mutex<LoggingState>>,
        reply: FullReply,
        post_call: PostCall,
    ) -> BoxFuture<'call, Result<Answer, Refusal>>
    where
        PostCall: Future<Output = Result<Answer, Refusal>> + Send + 'call,
    {
        Box::pin(async move {
            let deferred = state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .deferred
                .defer_async_logging;
            if !deferred {
                self.log_full_reply(state, reply);
                return post_call.await;
            }
            let answer = post_call.await;
            if answer.is_ok() {
                self.log_full_reply(state, reply);
            }
            answer
        })
    }
}

// the hidden params a typed result carries; a body that holds none has no cache verdict
fn cache_hit(result: &SuccessResult) -> Option<bool> {
    let Json::Object(fields) = result.response() else {
        return None;
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        return None;
    };
    if let Some(Json::Bool(hit)) = hidden.get("cache_hit") {
        return Some(*hit);
    }
    None
}
