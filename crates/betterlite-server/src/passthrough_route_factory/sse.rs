use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::response::Response;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException};
use futures_util::future::BoxFuture;

use super::ports::SseOpener;
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::sse_error_frames::{SseFailure, exception_from_sse};

const MEDIA_TYPE: &str = "text/event-stream";
const INTERNAL_SERVER_ERROR_TYPE: &str = "internal_server_error";

// the real open_sse_before_first_byte; the stash keeps the ProxyException's own headers across its SseFailure round trip
pub struct FirstByteSse;

#[async_trait]
impl SseOpener for FirstByteSse {
    async fn open(
        &self,
        produced: BoxFuture<'static, Result<ProducedResponse, Box<ProxyException>>>,
        ping_interval_seconds: Option<PingSetting>,
    ) -> Result<Response, Box<ProxyException>> {
        let stash: Arc<Mutex<Option<Box<ProxyException>>>> = Arc::new(Mutex::new(None));
        let failing = Arc::clone(&stash);
        let converted = async move {
            match produced.await {
                Ok(response) => Ok(response),
                Err(error) => {
                    *failing.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.clone());
                    Err(SseFailure::from(error.as_ref()))
                }
            }
        };
        match open_sse_before_first_byte(converted, ping_interval_seconds, MEDIA_TYPE, None).await {
            Ok(response) => Ok(response),
            Err(failure) => {
                let stashed = stash.lock().unwrap_or_else(PoisonError::into_inner).take();
                Err(stashed.unwrap_or_else(|| {
                    Box::new(exception_from_sse(
                        &failure,
                        INTERNAL_SERVER_ERROR_TYPE,
                        ExceptionCode::Status(500),
                    ))
                }))
            }
        }
    }
}
