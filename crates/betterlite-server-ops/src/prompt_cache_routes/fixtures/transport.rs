#![cfg(any(test, feature = "testing"))]

use crate::prompt_cache_routes::predict::host::{Capacity, Slot};
use async_trait::async_trait;
use betterlite_anthropic::count_tokens::handler::CountTokensTransport;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_http::proxy::{
    UpstreamResponse, outbound::OutboundRequest, transport_error::TransportError,
};
use betterlite_rate_limit::pre_call_hook::PreCallHookError;
use betterlite_redact::structured::Payload;
use std::{
    future::{Future, ready},
    sync::{Arc, Mutex, PoisonError},
};

pub(crate) struct Transport {
    pub(crate) events: Arc<Mutex<Vec<String>>>,
}
impl CountTokensTransport for Transport {
    fn send(
        &self,
        _request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("count".to_owned());
        ready(Ok(UpstreamResponse {
            status: 200,
            headers: http::HeaderMap::new(),
            body: br#"{"input_tokens":100}"#.to_vec(),
        }))
    }
}

pub(crate) struct Limiter {
    pub(crate) events: Arc<Mutex<Vec<String>>>,
    pub(crate) deny: bool,
}
struct Guard(Arc<Mutex<Vec<String>>>);
impl Slot for Guard {}
impl Drop for Guard {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("release".to_owned());
    }
}
#[async_trait]
impl Capacity for Limiter {
    async fn acquire(
        &self,
        _caller: &UserAPIKeyAuth,
        model: &str,
        _data: &RequestData,
    ) -> Result<Box<dyn Slot>, PreCallHookError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model.to_owned());
        if self.deny {
            let input = ProxyRateLimitErrorInit {
                detail: Payload::String("quota".to_owned()),
                headers: None,
                category: None,
                rate_limit_type: None,
                model: None,
                llm_provider: None,
            };
            return Err(PreCallHookError::RateLimited(Box::new(
                ProxyRateLimitError::new(input)
                    .map_err(|_error| PreCallHookError::AdmissionTaskLost)?,
            )));
        }
        Ok(Box::new(Guard(Arc::clone(&self.events))))
    }
}
