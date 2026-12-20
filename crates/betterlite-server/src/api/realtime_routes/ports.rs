use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::Request;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::{IntakePrincipal, RequestFacts};
use bytes::Bytes;
use secrecy::SecretString;

use crate::guardrails::callback_caps::errors::ProxyHookError;

use super::data::RealtimeCallsData;
use super::error::RealtimeFailure;

// B1103's add_litellm_data_to_request: the fields the handler passes on as data.
#[async_trait]
pub(crate) trait RealtimeCallsEnrich: Send + Sync {
    async fn enrich(
        &self,
        fields: RequestData,
        facts: &RequestFacts,
        principal: &IntakePrincipal,
    ) -> Result<RequestData, RealtimeFailure>;
}

// B8399's ProxyLogging call hooks; the two this route calls, and no success hook.
#[async_trait]
pub(crate) trait RealtimeCallsHooks: Send + Sync {
    async fn pre_call(&self, data: RealtimeCallsData) -> Result<RealtimeCallsData, ProxyHookError>;

    async fn post_call_failure(&self, data: &RealtimeCallsData, failure: &RealtimeFailure);
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PassThroughHooks;

#[async_trait]
impl RealtimeCallsHooks for PassThroughHooks {
    #[cfg_attr(test, mutants::skip)]
    async fn pre_call(&self, data: RealtimeCallsData) -> Result<RealtimeCallsData, ProxyHookError> {
        Ok(data)
    }

    async fn post_call_failure(&self, _data: &RealtimeCallsData, _failure: &RealtimeFailure) {}
}

// The router's chosen deployment, narrowed to what the SDK call receives from its litellm_params.
#[derive(Debug, Clone, Default)]
pub(crate) struct RoutedCalls {
    pub(crate) litellm_model: String,
    pub(crate) api_base: Option<String>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) timeout_seconds: f64,
    pub(crate) extra_headers: Option<BTreeMap<String, String>>,
    pub(crate) api_version: Option<String>,
}

// B014's route_request for route_type=arealtime_calls.
#[async_trait]
pub(crate) trait RealtimeCallsRouting: Send + Sync {
    async fn route(&self, model: &str) -> Result<RoutedCalls, RealtimeFailure>;
}

// The upstream answer this handler copies back: status, body bytes and the provider's content type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpstreamAnswer {
    pub(crate) status: u16,
    pub(crate) content_type: Option<String>,
    pub(crate) body: Bytes,
}

pub(crate) struct RealtimeCallsExchange<'call> {
    pub(crate) data: &'call RealtimeCallsData,
    pub(crate) routed: &'call RoutedCalls,
}

// B1010/B2456's SDK HTTP call for arealtime_calls.
#[async_trait]
pub(crate) trait RealtimeCallsDispatch: Send + Sync {
    async fn exchange(
        &self,
        exchange: RealtimeCallsExchange<'_>,
    ) -> Result<UpstreamAnswer, RealtimeFailure>;
}

// The ports, the salt key and the two clocks the router injects once per server.
pub(crate) struct RealtimeCallsServices {
    pub(crate) signing_key: Option<SecretString>,
    pub(crate) now: fn() -> f64,
    pub(crate) body_limit: fn(&Request<Body>) -> usize,
    pub(crate) enrich: Arc<dyn RealtimeCallsEnrich>,
    pub(crate) hooks: Arc<dyn RealtimeCallsHooks>,
    pub(crate) routing: Arc<dyn RealtimeCallsRouting>,
    pub(crate) dispatch: Arc<dyn RealtimeCallsDispatch>,
}
