use async_trait::async_trait;
use betterlite_core::api::messages_native_execute::entry::MessagesExecuteStream;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_http::error::HttpError;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

pub(super) struct HostSseStream {
    inner: BoxStream<'static, Result<Vec<u8>, HttpError>>,
}

impl HostSseStream {
    pub(super) fn new(inner: BoxStream<'static, Result<Vec<u8>, HttpError>>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl MessagesExecuteStream for HostSseStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        match self.inner.next().await {
            None => Ok(None),
            Some(Ok(bytes)) => Ok(Some(bytes)),
            Some(Err(error)) => Err(MessagesExecuteError::Raised(Box::new(RaisedException {
                class: "InternalServerError".to_owned(),
                message: error.to_string(),
                status: Some(500_u16),
                kind: None,
                param: None,
                code: None,
            }))),
        }
    }
}
