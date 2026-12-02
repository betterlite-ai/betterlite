use std::io::Error as IoError;
use std::sync::Arc;

use async_stream::stream;
use axum::body::{Body, Bytes};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_stream_logging::FileContentStreamingResponse;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use tokio::runtime::Handle;

use super::ports::ContentHooks;

// stream_file_content_with_logging: the SDK iterator, then the status, failure hook and aclose LiteLLM wraps it in
pub(super) struct ContentPump {
    response: Option<FileContentStreamingResponse>,
    hooks: Arc<dyn ContentHooks>,
    data: JsonObject,
    auth: UserAPIKeyAuth,
    finished: bool,
}

enum Step {
    Chunk(Vec<u8>),
    End,
    Failed(String),
}

impl ContentPump {
    pub(super) fn new(
        response: FileContentStreamingResponse,
        hooks: Arc<dyn ContentHooks>,
        data: JsonObject,
        auth: UserAPIKeyAuth,
    ) -> Self {
        Self {
            response: Some(response),
            hooks,
            data,
            auth,
            finished: false,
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
                    Some(Err(error)) => Step::Failed(error.to_string()),
                    None => Step::End,
                },
                Err(error) => Step::Failed(error.to_string()),
            }
        };
        match step {
            Step::Chunk(chunk) => Some(Ok(Bytes::from(chunk))),
            Step::End => {
                self.finish().await;
                None
            }
            Step::Failed(message) => self.fail(message).await,
        }
    }

    // the status runs only after the iterator ended, with the call id's fallback empty string
    async fn finish(&mut self) {
        self.finished = true;
        let call_id = match self.data.get("litellm_call_id") {
            Some(Json::Text(text)) => text.as_str(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => "",
        };
        self.hooks.success_status(call_id);
        self.close().await;
    }

    // the failure hook sees the original data, then the error propagates out of the committed body
    async fn fail(&mut self, message: String) -> Option<Result<Bytes, IoError>> {
        self.finished = true;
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
        if self.finished {
            return;
        }
        let Some(response) = self.response.take() else {
            return;
        };
        let Ok(handle) = Handle::try_current() else {
            return;
        };
        let _task = handle.spawn(async move {
            let mut response = response;
            let _closed = response.aclose().await;
        });
    }
}
