use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::response::Response;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_config::sections::settings::JsonValue;
use futures_util::future::BoxFuture;

use super::ports::SseOpener;
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::guardrails::callback_caps::errors::ProxyException;
use crate::sse_error_frames::{SseFailure, exception_detail_parts};

const MEDIA_TYPE: &str = "text/event-stream";
const INTERNAL_SERVER_ERROR: u16 = 500;
const INTERNAL_SERVER_ERROR_TYPE: &str = "internal_server_error";

// the real open_sse_before_first_byte; the stash keeps the ProxyException's own headers across its SseFailure round trip
pub struct FirstByteSse;

#[async_trait]
impl SseOpener for FirstByteSse {
    async fn open(
        &self,
        produced: BoxFuture<'static, Result<ProducedResponse, ProxyException>>,
        ping_interval_seconds: Option<PingSetting>,
    ) -> Result<Response, ProxyException> {
        let stash: Arc<Mutex<Option<ProxyException>>> = Arc::new(Mutex::new(None));
        let failing = Arc::clone(&stash);
        let converted = async move {
            match produced.await {
                Ok(response) => Ok(response),
                Err(error) => {
                    *failing.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.clone());
                    Err(SseFailure::from(&error))
                }
            }
        };
        match open_sse_before_first_byte(converted, ping_interval_seconds, MEDIA_TYPE, None).await {
            Ok(response) => Ok(response),
            Err(failure) => {
                let stashed = stash.lock().unwrap_or_else(PoisonError::into_inner).take();
                Err(stashed.unwrap_or_else(|| exception_of(&failure)))
            }
        }
    }
}

impl From<&ProxyException> for SseFailure {
    fn from(exception: &ProxyException) -> Self {
        Self {
            status_code: exception.code.parse::<u16>().ok(),
            code: Some(exception.code.clone()),
            error_type: Some(exception.error_type.clone()),
            param: exception.param.clone(),
            detail: Some(Box::new(JsonValue::String(exception.message.clone()))),
            provider_specific_fields: None,
        }
    }
}

// the shapes a late SseFailure carries back for a failure no stash recorded
fn exception_of(failure: &SseFailure) -> ProxyException {
    let message = failure
        .detail
        .as_deref()
        .map_or_else(String::new, |detail| exception_detail_parts(detail).0);
    let code = failure
        .code
        .clone()
        .or_else(|| failure.status_code.map(|status| status.to_string()))
        .unwrap_or_else(|| INTERNAL_SERVER_ERROR.to_string());
    ProxyException {
        message,
        error_type: failure
            .error_type
            .clone()
            .unwrap_or_else(|| INTERNAL_SERVER_ERROR_TYPE.to_owned()),
        param: failure.param.clone(),
        code,
        headers: BTreeMap::new(),
    }
}
