use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::usage::PassThroughCallState;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamJobKind, StreamLoggingJob, StreamLoggingQueue, StreamWork,
};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_logging::worker::Admission;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use http::HeaderMap;
use indexmap::IndexMap;
use tokio::sync::oneshot;

use super::WebSocketRelay;
use super::call::RelayCall;
use super::call_log::{build_call_log, snapshot_of};
use super::failure::SessionFailure;
use super::finish::RunTarget;
use super::session::Session;
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::input::PassThroughResponseBody;
use betterlite_server_passthrough::pass_through_logging::success_completion::completion::PassThroughSuccessCompletion;
use betterlite_server_passthrough::pass_through_logging::success_completion::exchange::{
    ExchangeBody, UpstreamExchange,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::input::CompletionInput;
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use betterlite_server_passthrough::passthrough::request_context::PassThroughKwargs;

const SUCCESS_RESULT: &str = "websocket_connection_successful";
const SUCCESS_TEXT: &str = "WebSocket connection successful";

pub(super) fn finish_success(
    relay: &WebSocketRelay,
    call: &RelayCall<'_>,
    session: &Mutex<Session>,
    target: &RunTarget,
    end_time: DateTime<FixedOffset>,
) -> Result<(), SessionFailure> {
    let url_route = call.args.endpoint.as_deref().unwrap_or("");
    let job = success_job(session, target, end_time, url_route, &relay.deps.redactor)?;
    enqueue_success(
        job,
        relay.deps.worker.as_ref(),
        relay.deps.binder.as_ref(),
        Arc::clone(&relay.deps.completion),
    );
    let mut status = IndexMap::new();
    status.insert("status".to_owned(), Json::Text(SUCCESS_RESULT.to_owned()));
    match relay
        .deps
        .hooks
        .post_call_success_hook(JsonMap::new(), call.auth, Json::Object(status))
    {
        Ok(_response) => Ok(()),
        Err(error) => Err(SessionFailure::from(error)),
    }
}

fn success_job(
    session: &Mutex<Session>,
    target: &RunTarget,
    end_time: DateTime<FixedOffset>,
    url_route: &str,
    redactor: &Redactor,
) -> Result<SuccessJob, SessionFailure> {
    let mut locked = session.lock().unwrap_or_else(PoisonError::into_inner);
    locked.state.payload.response_body = serde_json::to_value(&locked.messages).ok();
    let recorded = locked.logging.object.read(&mut snapshot_of);
    let snapshot = recorded.ok_or_else(|| {
        SessionFailure::Unexpected("the logging object holds no state to log".to_owned())
    })?;
    let call_log = build_call_log(snapshot, redactor).map_err(SessionFailure::from)?;
    Ok(SuccessJob {
        logging_obj: Arc::clone(&locked.logging.object),
        call_log,
        exchange: exchange_of(target),
        request_body: JsonMap::new(),
        url_route: url_route.to_owned(),
        start_time: locked.start_time,
        end_time,
        messages: locked.messages.clone(),
        state: PassThroughRequestState {
            call: PassThroughCallState::default(),
            payload: locked.state.payload.clone(),
        },
        kwargs: kwargs_entries(&locked.kwargs, &locked.overrides),
    })
}

fn exchange_of(target: &RunTarget) -> UpstreamExchange {
    UpstreamExchange {
        status_code: 200,
        response_headers: HeaderMap::new(),
        request_method: target.method.clone(),
        request_url: target.url.clone(),
        request_headers: target.request_headers.clone(),
        body: ExchangeBody::Text(SUCCESS_TEXT.to_owned()),
    }
}

// LiteLLM's success_kwargs: the kwargs copy, with the model and provider the Vertex setup frame wrote
fn kwargs_entries(kwargs: &PassThroughKwargs, overrides: &Metadata) -> PassThroughLoggingKwargs {
    let mut entries = kwargs.to_data();
    for (name, value) in overrides {
        entries.insert(name.clone(), value.clone());
    }
    PassThroughLoggingKwargs { entries }
}

struct SuccessJob {
    logging_obj: Arc<StreamLoggingObject>,
    call_log: LoggingState,
    exchange: UpstreamExchange,
    request_body: JsonMap,
    url_route: String,
    start_time: DateTime<FixedOffset>,
    end_time: DateTime<FixedOffset>,
    messages: Vec<JsonMap>,
    state: PassThroughRequestState,
    kwargs: PassThroughLoggingKwargs,
}

// the enqueue and the reservation bind are byte-for-byte the HTTP relay's, so both paths gate the job the same way
fn enqueue_success(
    job: SuccessJob,
    queue: &dyn StreamLoggingQueue,
    binder: &dyn ReservationBinder,
    completion: Arc<PassThroughSuccessCompletion>,
) {
    let logging_obj = Arc::clone(&job.logging_obj);
    let (release, wait) = oneshot::channel();
    let work = success_work(job, wait, completion);
    if let Admission::Rejected(reason) = queue.submit(StreamLoggingJob {
        kind: StreamJobKind::Success,
        work,
    }) {
        tracing::error!("Error scheduling pass-through relay logging: {reason:?}");
        return;
    }
    logging_obj.edit(&mut |logging| binder.bind(&mut logging.litellm_params));
    if release.send(()).is_err() {
        tracing::error!("The queued pass-through relay job stopped before reservation binding");
    }
}

fn success_work(
    job: SuccessJob,
    wait: oneshot::Receiver<()>,
    completion: Arc<PassThroughSuccessCompletion>,
) -> StreamWork {
    Box::pin(async move {
        if wait.await.is_err() {
            return;
        }
        let SuccessJob {
            logging_obj,
            mut call_log,
            exchange,
            request_body,
            url_route,
            start_time,
            end_time,
            messages,
            mut state,
            kwargs,
        } = job;
        let input = CompletionInput {
            logging_obj,
            call_log: &mut call_log,
            upstream: &exchange,
            response_body: Some(PassThroughResponseBody::List(messages)),
            url_route: &url_route,
            result: SUCCESS_RESULT,
            start_time,
            end_time,
            cache_hit: false,
            request_body,
            custom_llm_provider: None,
            state: &mut state,
            kwargs,
        };
        if let Err(error) = completion.complete(input).await {
            tracing::error!(%error, "the WebSocket pass-through success handler failed");
        }
    })
}
