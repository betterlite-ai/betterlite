use std::sync::Arc;

use async_stream::stream;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::thread_runs::records::RunEvent;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::shared_stream::call::StreamAbort;
use crate::shared_stream::sse::Emitted;

use super::dispatch::RunEntry;
use super::errors::ExceptionView;
use super::errors::provider::provider_exception;
use super::hooks::{RunEventSource, RunHookError, RunHooks, RunStreamFailure};

// The two model_dump_json calls' boundaries, as the generator's inner try and outer except read them.
pub(crate) trait GeneratorSteps: Send + Sync {
    // c.model_dump_json(exclude_none=True), its own exception escaping the inner try
    fn event_text(&self, event: &RunEvent) -> Result<String, ExceptionView>;
    // the yield inside the inner try, whose except frames the failure's text and continues
    fn write(&self, frame: &str) -> Result<(), WriteError>;
}

// The client sink's failed yield: a plain exception whose str() is the whole frame text.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WriteError {
    #[error("{message}")]
    Failed { message: String },
}

// pydantic serializes an SDK event with its None fields left out; false, 0, "" and [] stay
pub(crate) struct PlainSteps;

impl GeneratorSteps for PlainSteps {
    fn event_text(&self, event: &RunEvent) -> Result<String, ExceptionView> {
        let mut value =
            serde_json::to_value(event).map_err(|error| ExceptionView::plain(error.to_string()))?;
        prune_nulls(&mut value);
        serde_json::to_string(&value).map_err(|error| ExceptionView::plain(error.to_string()))
    }

    fn write(&self, _frame: &str) -> Result<(), WriteError> {
        Ok(())
    }
}

fn prune_nulls(value: &mut JsonValue) {
    match value {
        JsonValue::Object(fields) => {
            fields.retain(|_name, field| !field.is_null());
            for field in fields.values_mut() {
                prune_nulls(field);
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                prune_nulls(item);
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) => {}
    }
}

// async_assistants_data_generator: one streaming hook on the entered iterator, then frame every event.
pub(crate) fn assistant_stream(
    entry: RunEntry,
    key: Option<UserAPIKeyAuth>,
    hooks: Arc<dyn RunHooks>,
    steps: Arc<dyn GeneratorSteps>,
    data: JsonMap,
) -> BoxStream<'static, Result<Emitted, StreamAbort>> {
    let generator = stream! {
        tracing::debug!("inside generator");
        // async with response as chunk: the manager's request runs here, inside the generator's except
        let mut events = match open(entry, key.as_ref(), &hooks, &data).await {
            Ok(events) => events,
            Err(failure) => { for item in failure_frames(failure, &hooks, key.as_ref(), &data).await { yield item; } return; }
        };
        while let Some(item) = events.next().await {
            let event = match item {
                Ok(event) => event,
                Err(failure) => { for item in failure_frames(failure, &hooks, key.as_ref(), &data).await { yield item; } return; }
            };
            let text = match steps.event_text(&event) {
                Ok(text) => text,
                Err(view) => { for item in failure_frames(RunStreamFailure::Exception(view), &hooks, key.as_ref(), &data).await { yield item; } return; }
            };
            let frame = format!("data: {text}\n\n");
            match steps.write(&frame) {
                Ok(()) => yield Ok(Emitted::Frame(Bytes::from(frame))),
                Err(error) => yield Ok(Emitted::Frame(Bytes::from(format!("data: {error}\n\n")))),
            }
        }
        yield Ok(Emitted::Frame(Bytes::from_static(b"data: [DONE]\n\n")));
    };
    Box::pin(generator)
}

// async with response as chunk, then exactly one async_post_call_streaming_hook on the iterator.
async fn open(
    entry: RunEntry,
    key: Option<&UserAPIKeyAuth>,
    hooks: &Arc<dyn RunHooks>,
    data: &JsonMap,
) -> Result<RunEventSource, RunStreamFailure> {
    let events = entry.enter.await?;
    hooks
        .streaming(key, events, data)
        .await
        .map_err(|error| match error {
            RunHookError::Http(http) => RunStreamFailure::Http(http),
            RunHookError::Broken(message) => RunStreamFailure::Plain(message),
        })
}

// The exception a stream failure carries, as the route and the generator read its attributes.
pub(crate) fn failure_view(failure: &RunStreamFailure) -> ExceptionView {
    match failure {
        RunStreamFailure::Provider(error) => provider_exception(error),
        RunStreamFailure::Plain(message) => ExceptionView::plain(message.clone()),
        RunStreamFailure::Http(http) => ExceptionView::http(http.message.clone(), http.status),
        RunStreamFailure::Exception(view) => view.clone(),
    }
}

// The outer except: report once, rethrow an HTTPException, and frame any other failure's ProxyException.
async fn failure_frames(
    failure: RunStreamFailure,
    hooks: &Arc<dyn RunHooks>,
    key: Option<&UserAPIKeyAuth>,
    data: &JsonMap,
) -> Vec<Result<Emitted, StreamAbort>> {
    let view = failure_view(&failure);
    tracing::error!(
        "litellm.proxy.proxy_server.async_assistants_data_generator(): Exception occured - {}",
        view.message
    );
    tracing::debug!("An error occurred: {}", view.message);
    // post_call_failure_hook catches everything its callbacks raise, so only a broken hook reports
    if let Err(error) = hooks.failure(key, &view, data).await {
        match error {
            RunHookError::Broken(message) => tracing::error!(
                "post_call_failure_hook raised while reporting a stream failure: {message}"
            ),
            RunHookError::Http(_http) => {}
        }
    }
    match failure {
        RunStreamFailure::Http(http) => vec![Err(StreamAbort {
            status: http.status,
            detail: http.message,
        })],
        RunStreamFailure::Provider(_)
        | RunStreamFailure::Plain(_)
        | RunStreamFailure::Exception(_) => {
            vec![Ok(Emitted::Frame(Bytes::from(view.error_frame())))]
        }
    }
}
