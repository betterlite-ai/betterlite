use std::collections::BTreeMap;
use std::mem::take;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::gigachat_route::Settings as GigachatRouteSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::error::HttpError;
use betterlite_http::gigachat_tokens::error::GigachatAuthError;
use betterlite_http::gigachat_tokens::request::GigachatTokenRequest;
use betterlite_http::gigachat_tokens::tokens::GigachatTokens;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::watsonx_auth::WatsonxAuth;
use betterlite_openai::watsonx_auth::environment::WatsonxEnvironment;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use futures_util::StreamExt as _;
use futures_util::stream::iter as stream_iter;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt as _;

use super::super::{CatalogSource, VgwRouteDeps, router};
use crate::api::proxy_endpoint_support::ModelNameCatalog;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::caller_through_key_stage;
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::pass_through_lifecycle::handler::ports::SseByteStream;
use crate::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::relay::UpstreamResponse;
use crate::passthrough_route_helpers::router_relay::{
    RouterPassthrough, RouterPassthroughCall, RouterPassthroughError, RouterPassthroughReply,
};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;

pub(super) fn caller(fields: &str) -> AuthContext {
    caller_through_key_stage(fields)
}

pub(super) fn request(
    method: &str,
    uri: &str,
    context: Option<&AuthContext>,
    headers: &[(&str, &str)],
    body: Body,
) -> Request {
    let mut built = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        built = built.header(*name, *value);
    }
    let mut incoming = built.body(body).unwrap();
    if let Some(auth) = context {
        incoming.extensions_mut().insert(auth.clone());
    }
    incoming
}

pub(super) fn post_json(uri: &str, caller: Option<&AuthContext>, body: &str) -> Request {
    request(
        "POST",
        uri,
        caller,
        &[("content-type", "application/json")],
        Body::from(body.to_owned()),
    )
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: Vec<u8>,
}

impl Reply {
    pub(super) fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).unwrap()
    }

    pub(super) fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }

    pub(super) fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }
}

pub(super) async fn call(deps: VgwRouteDeps<RecordingProcessor>, request: Request) -> Reply {
    let response = router(deps).oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

pub(super) fn chunks(items: Vec<Result<Vec<u8>, HttpError>>) -> SseByteStream {
    stream_iter(items).boxed()
}

pub(super) fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

pub(super) fn metadata_value(metadata: &Metadata, key: &str) -> JsonValue {
    serde_json::to_value(metadata)
        .unwrap()
        .get(key)
        .cloned()
        .unwrap_or_default()
}

pub(super) fn upstream(status: u16, headers: &[(&str, &str)], body: &str) -> UpstreamResponse {
    UpstreamResponse {
        status,
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        body: Bytes::from(body.to_owned()),
    }
}

pub(super) struct FakeCatalog {
    pub(super) names: Vec<String>,
}

impl ModelNameCatalog for FakeCatalog {
    fn model_names(&self) -> Result<Vec<String>, LookupError> {
        Ok(self.names.clone())
    }
}

#[derive(Default)]
pub(super) struct RecordingRouter {
    reply: Mutex<Option<Result<RouterPassthroughReply, RouterPassthroughError>>>,
    calls: Mutex<Vec<RouterPassthroughCall>>,
}

impl RecordingRouter {
    pub(super) fn replying(&self, reply: Result<RouterPassthroughReply, RouterPassthroughError>) {
        *self.reply.lock().unwrap() = Some(reply);
    }

    pub(super) fn take_calls(&self) -> Vec<RouterPassthroughCall> {
        take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl RouterPassthrough for RecordingRouter {
    async fn passthrough_route(
        &self,
        call: RouterPassthroughCall,
    ) -> Result<RouterPassthroughReply, RouterPassthroughError> {
        self.calls.lock().unwrap().push(call);
        self.reply
            .lock()
            .unwrap()
            .take()
            .expect("one scripted router reply")
    }
}

#[derive(Default)]
pub(super) struct RecordingProcessor {
    call: Mutex<Option<ProcessorCall>>,
    reply: Mutex<Option<ProcessorReply>>,
}

pub(super) struct ProcessorCall {
    pub(super) record: IndexMap<String, JsonValue>,
    pub(super) method: String,
    pub(super) uri: String,
    pub(super) key_user: Option<String>,
    pub(super) has_router: bool,
    pub(super) model: Option<String>,
}

pub(super) enum ProcessorReply {
    Answer {
        status: StatusCode,
        content_type: Option<&'static str>,
        body: &'static str,
    },
    Fail,
}

impl RecordingProcessor {
    pub(super) fn replying(&self, reply: ProcessorReply) {
        *self.reply.lock().unwrap() = Some(reply);
    }

    pub(super) fn take_call(&self) -> ProcessorCall {
        self.call
            .lock()
            .unwrap()
            .take()
            .expect("one processor call")
    }
}

pub(super) struct ProcessorFailure;

impl IntoResponse for ProcessorFailure {
    fn into_response(self) -> Response {
        (StatusCode::IM_A_TEAPOT, "mapped failure").into_response()
    }
}

#[async_trait]
impl PassthroughProcessor<UserAPIKeyAuth, Arc<dyn RouterPassthrough>> for RecordingProcessor {
    type Error = ProcessorFailure;

    async fn process_passthrough(
        &self,
        call: PassthroughCall<UserAPIKeyAuth, Arc<dyn RouterPassthrough>>,
    ) -> Result<Response, ProcessorFailure> {
        let key_user = serde_json::to_value(&call.key)
            .unwrap()
            .get("user_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let recorded = ProcessorCall {
            record: call.record,
            method: call.request.method.as_str().to_owned(),
            uri: call.request.uri.to_string(),
            key_user,
            has_router: call.router.is_some(),
            model: call.model,
        };
        *self.call.lock().unwrap() = Some(recorded);
        let reply = self
            .reply
            .lock()
            .unwrap()
            .take()
            .expect("one scripted processor reply");
        match reply {
            ProcessorReply::Answer {
                status,
                content_type: mime,
                body,
            } => {
                let mut response = Response::new(Body::from(body));
                *response.status_mut() = status;
                if let Some(text) = mime {
                    response
                        .headers_mut()
                        .insert(header::CONTENT_TYPE, HeaderValue::from_static(text));
                }
                Ok(response)
            }
            ProcessorReply::Fail => Err(ProcessorFailure),
        }
    }
}

pub(super) enum TokenAnswer {
    Issue(&'static str),
    Fail,
}

pub(super) struct FakeTokens {
    answer: Mutex<TokenAnswer>,
    seen: Mutex<Vec<GigachatTokenRequest>>,
}

impl Default for FakeTokens {
    fn default() -> Self {
        Self {
            answer: Mutex::new(TokenAnswer::Issue("giga-token")),
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl FakeTokens {
    pub(super) fn failing(&self) {
        *self.answer.lock().unwrap() = TokenAnswer::Fail;
    }

    pub(super) fn take_seen(&self) -> Vec<GigachatTokenRequest> {
        take(&mut *self.seen.lock().unwrap())
    }
}

#[async_trait]
impl GigachatTokens for FakeTokens {
    async fn access_token(
        &self,
        request: &GigachatTokenRequest,
    ) -> Result<SecretString, GigachatAuthError> {
        self.seen.lock().unwrap().push(request.clone());
        match *self.answer.lock().unwrap() {
            TokenAnswer::Issue(token) => Ok(SecretString::from(token)),
            TokenAnswer::Fail => Err(GigachatAuthError::MissingCredentials),
        }
    }
}

pub(super) struct RouteCall {
    pub(super) params: PassThroughRouteParams,
    pub(super) method: String,
    pub(super) auth_user: Option<String>,
    pub(super) body: String,
}

pub(super) struct RouteAnswer {
    status: StatusCode,
    body: Vec<u8>,
}

pub(super) struct RecordingRoutes {
    calls: Mutex<Vec<RouteCall>>,
    answer: Mutex<RouteAnswer>,
    error: Mutex<Option<ProxyException>>,
}

impl Default for RecordingRoutes {
    fn default() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            answer: Mutex::new(RouteAnswer {
                status: StatusCode::OK,
                body: b"forwarded".to_vec(),
            }),
            error: Mutex::new(None),
        }
    }
}

impl RecordingRoutes {
    pub(super) fn take_calls(&self) -> Vec<RouteCall> {
        take(&mut *self.calls.lock().unwrap())
    }

    pub(super) fn failing(&self, exception: ProxyException) {
        *self.error.lock().unwrap() = Some(exception);
    }
}

#[async_trait]
impl PassThroughRoutes for RecordingRoutes {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        let method = call.request.method().as_str().to_owned();
        let auth_user = serde_json::to_value(call.auth)
            .unwrap()
            .get("user_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let raw = to_bytes(take(call.request.body_mut()), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(raw.to_vec()).unwrap();
        self.calls.lock().unwrap().push(RouteCall {
            params,
            method,
            auth_user,
            body,
        });
        let failure = self.error.lock().unwrap().take();
        if let Some(exception) = failure {
            return Err(Box::new(exception));
        }
        let (status, answer_body) = {
            let answer = self.answer.lock().unwrap();
            (answer.status, answer.body.clone())
        };
        let mut response = Response::new(Body::from(answer_body));
        *response.status_mut() = status;
        Ok(response)
    }
}

pub(super) struct Fixture {
    environment: Vec<(&'static str, &'static str)>,
    models: Vec<&'static str>,
    with_router: bool,
    gigachat_api_base: Option<&'static str>,
}

pub(super) struct Handles {
    pub(super) routes: Arc<RecordingRoutes>,
    pub(super) router: Option<Arc<RecordingRouter>>,
    pub(super) processor: Arc<RecordingProcessor>,
    pub(super) tokens: Arc<FakeTokens>,
}

impl Fixture {
    pub(super) fn new() -> Self {
        Self {
            environment: vec![
                ("VLLM_API_BASE", "https://vllm.example"),
                ("VLLM_API_KEY", "sk-vllm"),
                ("WATSONX_API_BASE", "https://wx.example"),
                ("WATSONX_TOKEN", "wx-token"),
            ],
            models: Vec::new(),
            with_router: true,
            gigachat_api_base: None,
        }
    }

    pub(super) fn models(mut self, models: &[&'static str]) -> Self {
        self.models = models.to_vec();
        self
    }

    pub(super) fn without_router(mut self) -> Self {
        self.with_router = false;
        self
    }

    pub(super) fn gigachat_api_base(mut self, base: &'static str) -> Self {
        self.gigachat_api_base = Some(base);
        self
    }

    pub(super) fn without(mut self, name: &str) -> Self {
        self.environment.retain(|(key, _value)| *key != name);
        self
    }

    pub(super) fn build(self) -> (VgwRouteDeps<RecordingProcessor>, Handles) {
        let environment = self.environment_map();
        let (credentials, watsonx) = Self::dependencies(&environment);
        let routes = Arc::new(RecordingRoutes::default());
        let processor = Arc::new(RecordingProcessor::default());
        let tokens = Arc::new(FakeTokens::default());
        let router_recorder = self
            .with_router
            .then(|| Arc::new(RecordingRouter::default()));
        let passthrough_router_port: Option<Arc<dyn RouterPassthrough>> =
            router_recorder.as_ref().map_or_else(
                || None,
                |configured| {
                    let recorder: Arc<RecordingRouter> = Arc::clone(configured);
                    let port: Arc<dyn RouterPassthrough> = recorder;
                    Some(port)
                },
            );
        let deps = VgwRouteDeps {
            routes: Arc::<RecordingRoutes>::clone(&routes),
            credentials: Arc::new(credentials),
            catalog: self.catalog(),
            router: passthrough_router_port,
            processor: Arc::clone(&processor),
            tokens: Arc::<FakeTokens>::clone(&tokens),
            gigachat_route: GigachatRouteSettings {
                api_base: self.gigachat_api_base.map(str::to_owned),
            },
            watsonx,
        };
        (
            deps,
            Handles {
                routes,
                router: router_recorder,
                processor,
                tokens,
            },
        )
    }

    fn environment_map(&self) -> BTreeMap<String, String> {
        self.environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn dependencies(
        environment: &BTreeMap<String, String>,
    ) -> (PassthroughEndpointRouter, Arc<WatsonxAuth<ProxiedClient>>) {
        let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
        let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
        let lookup: Arc<dyn EnvironmentLookup + Send + Sync> = Arc::new(environment.clone());
        let watsonx = Arc::new(
            WatsonxAuth::new(
                WatsonxEnvironment::from_lookup(lookup.as_ref()),
                client,
                Arc::new(|| 0.0_f64),
            )
            .unwrap(),
        );
        let credentials = PassthroughEndpointRouter {
            deployments: Vec::new(),
            resolve_provider: Arc::new(|_model, _provider| None),
            credentials: CredentialSnapshot::new(Vec::new()),
            secrets: LiveSecrets {
                lookup: Arc::new(SecretLookup::environment_only()),
                environment: Arc::new(AsyncMutex::new(environment.clone())),
            },
            vertex_by_deployment_key: BTreeMap::new(),
            default_vertex_config: None,
        };
        (credentials, watsonx)
    }

    fn catalog(&self) -> Option<Arc<CatalogSource>> {
        if self.models.is_empty() {
            return None;
        }
        let names: Vec<String> = self.models.iter().map(|name| (*name).to_owned()).collect();
        let source: Arc<CatalogSource> = Arc::new(FakeCatalog { names });
        Some(source)
    }
}
