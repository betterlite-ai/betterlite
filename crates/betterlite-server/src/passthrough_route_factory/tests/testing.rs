use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;

use super::ports::{
    AdapterAnswer, AdapterCall, AdapterRoute, Adapters, CompletionAdapter, CompletionRuntime,
    CustomHeaderCall, EnrichCall, PassThroughRelay, RouterFacts, SseOpener,
};
use crate::first_byte_sse::ProducedResponse;
use crate::pass_through_lifecycle::handler::{PassThroughReply, ReplyBody};
use crate::pass_through_lifecycle::request_prep::types::{IncomingRequest, PassThroughArgs};

// the get_custom_headers arguments one completion call passed
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderCallRecord {
    pub model_id: Option<String>,
    pub cache_key: Option<String>,
    pub api_base: Option<String>,
    pub version: Option<String>,
    pub response_cost: Option<JsonValue>,
}

// every observation a scripted run makes and every answer it gives back
#[derive(Default)]
pub struct ScriptedState {
    pub router: Option<RouterFacts>,
    pub recognized: Vec<String>,
    pub adapter: Option<Arc<dyn CompletionAdapter>>,
    pub headers: HeaderMap,
    pub answer: AdapterAnswer,
    pub failure: Option<ProxyException>,
    pub reply: Option<PassThroughReply>,
    pub relay_failure: Option<ProxyException>,
    pub pre_call_failure: Option<ProxyException>,
    pub pre_call_calls: Vec<(String, JsonMap)>,
    pub enriched_calls: Vec<(JsonMap, Option<String>)>,
    pub adapter_called: Vec<(AdapterRoute, JsonMap)>,
    pub failed: Vec<(String, JsonMap)>,
    pub statuses: Vec<(String, String)>,
    pub header_calls: Vec<HeaderCallRecord>,
    pub installed: Vec<(String, Arc<dyn CompletionAdapter>)>,
    pub resolved: Vec<(String, Option<String>)>,
    pub relayed: Vec<(PassThroughArgs, IncomingRequest)>,
    pub pings: Vec<Option<PingSetting>>,
}

// the one scripted double the completion handler, the factory and the relay point at
#[derive(Default)]
pub struct Scripted {
    shared: Mutex<ScriptedState>,
}

pub struct StubAdapter;

impl CompletionAdapter for StubAdapter {}

impl Scripted {
    pub fn state(&self) -> MutexGuard<'_, ScriptedState> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl CompletionRuntime for Scripted {
    async fn add_litellm_data(&self, call: EnrichCall<'_>) -> Result<JsonMap, Box<ProxyException>> {
        let mut data = call.data;
        data.insert("scripted_enrichment".to_owned(), JsonValue::Bool(true));
        self.state().enriched_calls.push((
            call.general_settings.clone(),
            call.version.map(str::to_owned),
        ));
        Ok(data)
    }

    async fn pre_call_hook(
        &self,
        _key: &UserAPIKeyAuth,
        mut data: JsonMap,
        call_type: &str,
    ) -> Result<JsonMap, Box<ProxyException>> {
        self.state()
            .pre_call_calls
            .push((call_type.to_owned(), data.clone()));
        let pre_call_failure = self.state().pre_call_failure.clone();
        if let Some(failure) = pre_call_failure {
            return Err(Box::new(failure));
        }
        data.insert(
            "scripted_pre_call".to_owned(),
            JsonValue::String(call_type.to_owned()),
        );
        Ok(data)
    }

    async fn post_call_failure_hook(
        &self,
        _key: &UserAPIKeyAuth,
        error: &ProxyException,
        data: &JsonMap,
    ) {
        self.state()
            .failed
            .push((error.message.clone(), data.clone()));
    }

    async fn update_request_status(&self, litellm_call_id: &str, status: &str) {
        self.state()
            .statuses
            .push((litellm_call_id.to_owned(), status.to_owned()));
    }

    fn router(&self) -> Option<RouterFacts> {
        self.state().router.clone()
    }

    fn is_recognized_model(&self, model: &str) -> bool {
        self.state().recognized.iter().any(|name| name == model)
    }

    async fn adapter_completion(
        &self,
        call: AdapterCall<'_>,
    ) -> Result<AdapterAnswer, Box<ProxyException>> {
        let mut state = self.state();
        state.adapter_called.push((call.route, call.data.clone()));
        if let Some(failure) = state.failure.clone() {
            return Err(Box::new(failure));
        }
        Ok(state.answer.clone())
    }

    fn custom_headers(&self, call: CustomHeaderCall<'_>) -> Result<HeaderMap, Box<ProxyException>> {
        let mut state = self.state();
        state.header_calls.push(HeaderCallRecord {
            model_id: call.model_id.map(str::to_owned),
            cache_key: call.cache_key.map(str::to_owned),
            api_base: call.api_base.map(str::to_owned),
            version: call.version.map(str::to_owned),
            response_cost: call.response_cost.cloned(),
        });
        Ok(state.headers.clone())
    }
}

impl Adapters for Scripted {
    fn resolve(
        &self,
        value: &str,
        config_file_path: Option<&str>,
    ) -> Option<Arc<dyn CompletionAdapter>> {
        let mut state = self.state();
        state
            .resolved
            .push((value.to_owned(), config_file_path.map(str::to_owned)));
        state.adapter.clone()
    }

    fn install(&self, adapter_id: &str, adapter: Arc<dyn CompletionAdapter>) {
        self.state()
            .installed
            .push((adapter_id.to_owned(), adapter));
    }
}

#[async_trait]
impl SseOpener for Scripted {
    async fn open(
        &self,
        produced: BoxFuture<'static, Result<ProducedResponse, Box<ProxyException>>>,
        ping_interval_seconds: Option<PingSetting>,
    ) -> Result<Response, Box<ProxyException>> {
        self.state().pings.push(ping_interval_seconds);
        match produced.await? {
            ProducedResponse::Plain(response) => Ok(response),
            ProducedResponse::Streaming(streamed) => {
                let mut response = Response::new(Body::from_stream(streamed.body));
                *response.status_mut() = streamed.status;
                *response.headers_mut() = streamed.headers;
                Ok(response)
            }
        }
    }
}

#[async_trait]
impl PassThroughRelay for Scripted {
    async fn relay(
        &self,
        args: &PassThroughArgs,
        req: &IncomingRequest,
        _auth: &UserAPIKeyAuth,
    ) -> Result<PassThroughReply, Box<ProxyException>> {
        let mut state = self.state();
        state.relayed.push((args.clone(), req.clone()));
        if let Some(failure) = state.relay_failure.clone() {
            return Err(Box::new(failure));
        }
        Ok(state.reply.take().unwrap_or_else(empty_reply))
    }
}

fn empty_reply() -> PassThroughReply {
    PassThroughReply {
        status: 200,
        headers: IndexMap::new(),
        body: ReplyBody::Bytes(Bytes::new()),
    }
}
