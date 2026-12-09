use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::first_byte_sse::{
    HookRaised, LateFailureHook, ProducedResponse, open_sse_before_first_byte,
};
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::sse_error_frames::SseFailure;

use super::super::dispatch::{RunDispatch, RunDispatched};
use super::super::errors::ExceptionView;
use super::super::errors::failures::dispatch_exception;
use super::super::generator::assistant_stream;
use super::super::hooks::{HttpExceptionView, RunHookError, RunHooks};
use super::super::state::RunRouteState;
use super::{RunCall, keepalive_interval, slot_view};

// produce_run_stream wrapped by open_sse_before_first_byte: the manager, the generator and the
// streaming hook all run lazily inside produce, so a keepalive can precede the first event.
pub(super) async fn respond(
    call: &RunCall<'_>,
    dispatch: Arc<dyn RunDispatch>,
    thread_id: String,
    data: BTreeMap<String, Json>,
    hook_data: JsonMap,
    key: Option<UserAPIKeyAuth>,
) -> Response {
    let interval = keepalive_interval(call.server, &data);
    let slot = Arc::new(Mutex::new(None));
    let key_for_failure = key.clone();
    let produce = produce_run_stream(
        Arc::clone(call.run),
        dispatch,
        thread_id,
        data,
        key,
        hook_data.clone(),
        Arc::clone(&slot),
    );
    let audit = Arc::new(AuditLateFailure {
        hooks: Arc::clone(&call.run.hooks),
        key: key_for_failure.clone(),
        data: hook_data.clone(),
        slot: Arc::clone(&slot),
    });
    match open_sse_before_first_byte(produce, interval, "text/event-stream", Some(audit)).await {
        Ok(response) => response,
        Err(failure) => {
            let view = slot_view(&slot, &failure);
            call.fail(key_for_failure.as_ref(), &hook_data, view).await
        }
    }
}

async fn produce_run_stream(
    run: Arc<RunRouteState>,
    dispatch: Arc<dyn RunDispatch>,
    thread_id: String,
    data: BTreeMap<String, Json>,
    key: Option<UserAPIKeyAuth>,
    hook_data: JsonMap,
    slot: Arc<Mutex<Option<ExceptionView>>>,
) -> Result<ProducedResponse, SseFailure> {
    let entry = match dispatch.dispatch(&thread_id, &data).await {
        Ok(RunDispatched::Streaming(entry)) => entry,
        Ok(RunDispatched::Polled(_reply)) => {
            return stash_failure(&slot, "the streaming request returned a polled run");
        }
        Err(error) => return stash_view(&slot, dispatch_exception(&error)),
    };
    // router.arun_thread builds the manager here; entering it and reading the provider run inside the generator
    let events = assistant_stream(
        entry,
        key,
        Arc::clone(&run.hooks),
        Arc::clone(&run.steps),
        hook_data,
    );
    // create_response(media_type="text/event-stream", headers={}): no call id in the body
    Ok(first_chunk_answer(events, HeaderMap::new(), None, false).await)
}

// The failure produce raises before the first byte, recorded for the route's except and the audit.
fn stash_view(
    slot: &Mutex<Option<ExceptionView>>,
    view: ExceptionView,
) -> Result<ProducedResponse, SseFailure> {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(view.clone());
    Err(view.to_late_failure())
}

fn stash_failure(
    slot: &Mutex<Option<ExceptionView>>,
    message: &str,
) -> Result<ProducedResponse, SseFailure> {
    stash_view(slot, ExceptionView::plain(String::from(message)))
}

// audit_late_failure: report once; the hook's HTTPException decides the frame, anything else keeps the real error.
struct AuditLateFailure {
    hooks: Arc<dyn RunHooks>,
    key: Option<UserAPIKeyAuth>,
    data: JsonMap,
    slot: Arc<Mutex<Option<ExceptionView>>>,
}

#[async_trait]
impl LateFailureHook for AuditLateFailure {
    async fn late_failure(&self, failure: &SseFailure) -> Result<Option<SseFailure>, HookRaised> {
        let view = slot_view(&self.slot, failure);
        match self
            .hooks
            .failure(self.key.as_ref(), &view, &self.data)
            .await
        {
            Ok(Some(http)) => Ok(Some(http_failure(&http))),
            Ok(None) => Ok(Some(view.to_late_failure())),
            Err(RunHookError::Http(http)) => Err(HookRaised::Replacement(http_failure(&http))),
            Err(RunHookError::Broken(message)) => {
                tracing::error!(
                    "post_call_failure_hook raised while reporting a late failure: {message}"
                );
                Ok(Some(view.to_late_failure()))
            }
        }
    }
}

// sse_error_payload(HTTPException): its status_code, its detail as the message, and no type or param
fn http_failure(http: &HttpExceptionView) -> SseFailure {
    SseFailure {
        status_code: Some(http.status),
        code: None,
        error_type: None,
        param: None,
        detail: Some(Box::new(JsonValue::String(http.message.clone()))),
        provider_specific_fields: None,
    }
}
