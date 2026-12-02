use std::io::Error as IoError;
use std::sync::Arc;

use async_stream::stream;
use axum::body::{Body, Bytes};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_stream_logging::FileContentStreamingResponse;
use betterlite_core::api::file_stream_logging::source::StreamError;
use betterlite_models::model_registration::JsonObject;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::open::text;
use super::ports::ContentHooks;

// stream_file_content_with_logging: the SDK iterator, then the status, failure hook and aclose LiteLLM wraps it in
pub(super) struct ContentPump {
    response: Option<FileContentStreamingResponse>,
    hooks: Arc<dyn ContentHooks>,
    data: JsonObject,
    auth: UserAPIKeyAuth,
    tasks: TaskTracker,
}

enum Step {
    Chunk(Vec<u8>),
    End,
    Cancelled,
    Failed(StreamError),
}

impl ContentPump {
    pub(super) fn new(
        response: FileContentStreamingResponse,
        hooks: Arc<dyn ContentHooks>,
        data: JsonObject,
        auth: UserAPIKeyAuth,
        tasks: TaskTracker,
    ) -> Self {
        Self {
            response: Some(response),
            hooks,
            data,
            auth,
            tasks,
        }
    }

    pub(super) fn body(mut self) -> Body {
        Body::from_stream(stream! {
            loop {
                match self.next_chunk().await {
                    Some(Ok(chunk)) => yield Ok(chunk),
                    Some(Err(error)) => {
                        yield Err(error);
                        break;
                    }
                    None => break,
                }
            }
        })
    }

    async fn next_chunk(&mut self) -> Option<Result<Bytes, IoError>> {
        let step = {
            let Some(response) = self.response.as_mut() else {
                return None;
            };
            match response.async_iter() {
                Ok(mut iter) => match iter.next_chunk().await {
                    Some(Ok(chunk)) => Step::Chunk(chunk),
                    Some(Err(StreamError::Cancelled)) => Step::Cancelled,
                    Some(Err(error)) => Step::Failed(error),
                    None => Step::End,
                },
                Err(error) => Step::Failed(error),
            }
        };
        match step {
            Step::Chunk(chunk) => Some(Ok(Bytes::from(chunk))),
            Step::End => {
                self.finish().await;
                None
            }
            // a cancellation bypasses the Exception handler, so only the finally's close runs
            Step::Cancelled => {
                self.close().await;
                None
            }
            Step::Failed(error) => self.fail(error).await,
        }
    }

    // the status runs only after the iterator ended, with the call id's fallback empty string
    async fn finish(&mut self) {
        let call_id = text(&self.data, "litellm_call_id").unwrap_or_default();
        self.hooks.success_status(call_id);
        self.close().await;
    }

    // the failure hook sees the original data, then the error propagates out of the committed body
    async fn fail(&mut self, error: StreamError) -> Option<Result<Bytes, IoError>> {
        let message = error.to_string();
        self.hooks
            .post_call_failure(&self.data, &self.auth, &message)
            .await;
        self.close().await;
        Some(Err(IoError::other(message)))
    }

    // both endings await the iterator's aclose when it has one
    async fn close(&mut self) {
        if let Some(mut response) = self.response.take() {
            let _closed = response.aclose().await;
        }
    }
}

// a stream the client abandoned still closes the upstream, with no success or failure callback invented
impl Drop for ContentPump {
    fn drop(&mut self) {
        let Some(response) = self.response.take() else {
            return;
        };
        let Ok(_handle) = Handle::try_current() else {
            return;
        };
        let _task = self.tasks.spawn(async move {
            let mut response = response;
            if let Err(error) = response.aclose().await {
                tracing::error!(error = %error, "the file content stream could not be closed");
            }
        });
    }
}
