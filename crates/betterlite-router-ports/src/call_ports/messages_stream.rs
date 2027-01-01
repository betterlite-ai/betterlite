use super::errors::{fallback_error, router_from_generic};
use super::fallbacks::GenericFallbacksAdapter;
use super::messages_attempt::{MessagesAttemptAdapter, MessagesConfig};
use crate::completion_ports::stamps::hook_stamps;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_router::chat_stream_fallback::ports::{Launch, StreamFailure};
use betterlite_router::native_stream_fallback::ports::{
    FallbackLauncher, FallbackResponse, FallbackStream, PrimaryStream,
};
use betterlite_router::native_stream_fallback::{
    NativeStreamFallback, NativeStreamFallbackError as NativeError, StreamIdentity,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream, error::GenericError};
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use betterlite_sdk::router_generic::ports::{
    AttemptFailure, AttemptSuccess, GenericAttempt, MessagesAttempt as _,
};
use std::sync::Arc;
use tokio::sync::Mutex;
pub(super) struct LivePrimary(pub(super) Arc<Mutex<Box<dyn GenericStream>>>);
#[async_trait]
impl PrimaryStream for LivePrimary {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StreamFailure> {
        let mut stream = self.0.lock().await;
        stream.next_chunk().await.map_err(failure_of)
    }
    fn model(&self) -> Option<String> {
        let stream = self.0.try_lock().ok()?;
        stream.model()
    }
    async fn close(&mut self) {
        self.0.lock().await.close().await;
    }
}
fn failure_of(error: GenericError) -> StreamFailure {
    let RouterError {
        class, original, ..
    } = router_from_generic(error);
    StreamFailure {
        class,
        original: original.map(|inner| *inner),
    }
}
struct HopStream {
    stream: Box<dyn GenericStream>,
}
#[async_trait]
impl FallbackStream for HopStream {
    fn model(&self) -> Option<String> {
        self.stream.model()
    }
    fn hidden_params(&self) -> JsonObject {
        self.stream.hidden_params()
    }
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StreamFailure> {
        self.stream.next_chunk().await.map_err(failure_of)
    }
    async fn close(&mut self) {
        self.stream.close().await;
    }
}
pub(super) struct MessagesLauncher {
    pub(super) source: Arc<dyn RouterSource>,
    pub(super) config: Arc<MessagesConfig>,
    pub(super) plain: Arc<dyn GenericAttempt>,
}
#[async_trait]
impl GenericAttempt for MessagesLauncher {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.call_for_retry(request)
            .await
            .map(|answer| answer.outcome)
            .map_err(|failure| failure.error)
    }
    async fn call_for_retry(&self, request: RequestMap) -> Result<AttemptSuccess, AttemptFailure> {
        MessagesAttemptAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
        }
        .attempt(request, Arc::clone(&self.plain))
        .await
    }
}
fn fallback_run(launch: Launch, plain: &dyn GenericAttempt) -> Result<FallbackRun, StreamFailure> {
    if launch.disable_fallbacks {
        return Err(StreamFailure {
            class: launch.failure,
            original: None,
        });
    }
    Ok(FallbackRun {
        request: launch.kwargs,
        fallbacks: launch.fallbacks,
        context_window_fallbacks: launch.context_window_fallbacks,
        content_policy_fallbacks: launch.content_policy_fallbacks,
        include_fallback_errors: launch.include_fallback_errors,
        caller: plain.caller(),
    })
}
#[async_trait]
impl FallbackLauncher for MessagesLauncher {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure> {
        // Starting a fresh walk would clear the stamped tier and call the marker again.
        let pending = hook_stamps(&launch.kwargs)
            .selection
            .map(|_| launch.failure.clone());
        let run = fallback_run(launch, self.plain.as_ref())?;
        let attempt: Arc<dyn GenericAttempt> = Arc::new(Self {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
            plain: Arc::clone(&self.plain),
        });
        let adapter = GenericFallbacksAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config.fallbacks),
        };
        match adapter.walk(Box::new(run), attempt, pending).await {
            Ok(GenericOutcome::Json(body)) => Ok(FallbackResponse::NonStreaming(Box::new(body))),
            Ok(GenericOutcome::Stream(stream)) => {
                Ok(FallbackResponse::Stream(Box::new(HopStream { stream })))
            }
            Ok(GenericOutcome::Bytes(_) | GenericOutcome::Http(_)) => Err(StreamFailure {
                class: plain_error("the anthropic messages fallback has no JSON or stream"),
                original: None,
            }),
            Err(error) => Err(failure_of(error)),
        }
    }
}
fn native_error(error: NativeError) -> GenericError {
    match error {
        NativeError::Raised { class } => GenericError::from(class),
        NativeError::Preparation(preparation_error) => {
            GenericError::from(fallback_error(preparation_error).class)
        }
        NativeError::ResponseEvents(response_error) => {
            GenericError::from(plain_error(&response_error.to_string()))
        }
    }
}
pub(super) struct NativeMessagesStream {
    pub(super) inner: NativeStreamFallback,
    pub(super) primary: Arc<Mutex<Box<dyn GenericStream>>>,
}
#[async_trait]
impl GenericStream for NativeMessagesStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        self.inner.next().await.map_err(native_error)
    }
    async fn close(&mut self) {
        self.inner.close().await;
    }
    fn hidden_params(&self) -> HiddenParams {
        StreamIdentity::from(&self.inner).hidden_params.clone()
    }
    fn has_buffered_provider_output(&self) -> bool {
        !StreamIdentity::from(&self.inner).adopted
            && self
                .primary
                .try_lock()
                .is_ok_and(|stream| stream.has_buffered_provider_output())
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        if StreamIdentity::from(&self.inner).adopted {
            return None;
        }
        self.primary.try_lock().ok()?.chunks()
    }
    fn messages(&self) -> Option<Vec<Json>> {
        if StreamIdentity::from(&self.inner).adopted {
            return None;
        }
        self.primary.try_lock().ok()?.messages()
    }
    fn model(&self) -> Option<String> {
        StreamIdentity::from(&self.inner).model.map(str::to_owned)
    }
}
