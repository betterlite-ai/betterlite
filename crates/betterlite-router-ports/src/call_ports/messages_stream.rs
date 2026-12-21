use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_router::chat_stream_fallback::ports::{Launch, StreamFailure};
use betterlite_router::native_stream_fallback::ports::{
    FallbackLauncher, FallbackResponse, FallbackStream, PrimaryStream,
};
use betterlite_router::native_stream_fallback::{
    NativeStreamFallback, NativeStreamFallbackError, StreamIdentity,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream};
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use betterlite_sdk::router_generic::ports::{
    GenericAttempt, GenericFallbacks as _, MessagesAttempt as _,
};
use tokio::sync::Mutex;

use super::errors::{fallback_error, router_from_generic};
use super::fallbacks::GenericFallbacksAdapter;
use super::messages_attempt::{MessagesAttemptAdapter, MessagesConfig};
use crate::router_source::RouterSource;

pub(super) struct LivePrimary {
    pub(super) stream: Arc<Mutex<Box<dyn GenericStream>>>,
}

#[async_trait]
impl PrimaryStream for LivePrimary {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StreamFailure> {
        self.stream
            .lock()
            .await
            .next_chunk()
            .await
            .map_err(failure_of)
    }

    fn model(&self) -> Option<String> {
        self.stream
            .try_lock()
            .ok()
            .and_then(|stream| stream.model())
    }

    async fn close(&mut self) {
        self.stream.lock().await.close().await;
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

struct HopAttempt {
    source: Arc<dyn RouterSource>,
    config: Arc<MessagesConfig>,
    plain: Arc<dyn GenericAttempt>,
}

#[async_trait]
impl GenericAttempt for HopAttempt {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        MessagesAttemptAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
        }
        .attempt(request, Arc::clone(&self.plain))
        .await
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
impl FallbackLauncher for MessagesLauncher {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure> {
        let Launch {
            failure,
            kwargs,
            fallbacks,
            context_window_fallbacks,
            content_policy_fallbacks,
            include_fallback_errors,
            disable_fallbacks,
            ..
        } = launch;
        if disable_fallbacks {
            return Err(StreamFailure {
                class: failure,
                original: None,
            });
        }
        let run = FallbackRun {
            request: kwargs,
            fallbacks,
            context_window_fallbacks,
            content_policy_fallbacks,
            include_fallback_errors,
        };
        let attempt: Arc<dyn GenericAttempt> = Arc::new(HopAttempt {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
            plain: Arc::clone(&self.plain),
        });
        let adapter = GenericFallbacksAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config.fallbacks),
        };
        match adapter.run(Box::new(run), attempt).await {
            Ok(GenericOutcome::Json(body)) => Ok(FallbackResponse::NonStreaming(Box::new(body))),
            Ok(GenericOutcome::Stream(stream)) => {
                Ok(FallbackResponse::Stream(Box::new(HopStream { stream })))
            }
            Ok(GenericOutcome::Bytes(_) | GenericOutcome::Http(_)) => Err(StreamFailure {
                class: plain_error(
                    "the anthropic messages fallback did not answer with JSON or a stream",
                ),
                original: None,
            }),
            Err(error) => Err(failure_of(error)),
        }
    }
}

fn native_error(error: NativeStreamFallbackError) -> GenericError {
    match error {
        NativeStreamFallbackError::Raised { class } => GenericError::from(class),
        NativeStreamFallbackError::Preparation(error) => {
            GenericError::from(fallback_error(error).class)
        }
        NativeStreamFallbackError::ResponseEvents(error) => {
            GenericError::from(plain_error(&error.to_string()))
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
        if StreamIdentity::from(&self.inner).adopted {
            return false;
        }
        self.primary
            .try_lock()
            .is_ok_and(|stream| stream.has_buffered_provider_output())
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        if StreamIdentity::from(&self.inner).adopted {
            return None;
        }
        self.primary
            .try_lock()
            .ok()
            .and_then(|stream| stream.chunks())
    }

    fn messages(&self) -> Option<Vec<Json>> {
        if StreamIdentity::from(&self.inner).adopted {
            return None;
        }
        self.primary
            .try_lock()
            .ok()
            .and_then(|stream| stream.messages())
    }

    fn model(&self) -> Option<String> {
        StreamIdentity::from(&self.inner).model.map(str::to_owned)
    }
}
