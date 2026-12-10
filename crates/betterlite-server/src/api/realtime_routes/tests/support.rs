use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::{IntakePrincipal, RequestFacts};
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, OsNonces, StoredCipher, StoredValue,
};
use bytes::Bytes;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use crate::guardrails::callback_caps::errors::ProxyHookError;

use super::super::RealtimeCallsData;
use super::super::error::RealtimeFailure;
use super::super::ports::{
    RealtimeCallsDispatch, RealtimeCallsEnrich, RealtimeCallsExchange, RealtimeCallsHooks,
    RealtimeCallsRouting, RealtimeCallsServices, RoutedCalls, UpstreamAnswer,
};
use super::super::router;

pub(super) const NOW: f64 = 1000.0;
pub(super) const SALT: &str = "b084-test-salt";
pub(super) const ROUTED_MODEL: &str = "openai/gpt-4o-realtime-preview";
pub(super) const SDP: &[u8] = b"v=0\r\n";

// The fake ports one request reaches, in the order the handler calls them.
pub(super) struct Fake {
    pub events: Mutex<Vec<&'static str>>,
    pub enriched: Mutex<Vec<RequestData>>,
    pub facts: Mutex<Vec<RequestFacts>>,
    pub principals: Mutex<Vec<IntakePrincipal>>,
    pub hook_data: Mutex<Vec<RealtimeCallsData>>,
    pub hook_failure: Mutex<Option<ProxyHookError>>,
    pub post_data: Mutex<Vec<RealtimeCallsData>>,
    pub post_failures: Mutex<Vec<RealtimeFailure>>,
    pub enrich_failure: Mutex<Option<RealtimeFailure>>,
    pub routed_models: Mutex<Vec<String>>,
    pub routed: Mutex<RoutedCalls>,
    pub route_failure: Mutex<Option<RealtimeFailure>>,
    pub exchanges: Mutex<Vec<RealtimeCallsData>>,
    pub exchange_routes: Mutex<Vec<RoutedCalls>>,
    pub answer: Mutex<Result<UpstreamAnswer, RealtimeFailure>>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            enriched: Mutex::new(Vec::new()),
            facts: Mutex::new(Vec::new()),
            principals: Mutex::new(Vec::new()),
            hook_data: Mutex::new(Vec::new()),
            hook_failure: Mutex::new(None),
            post_data: Mutex::new(Vec::new()),
            post_failures: Mutex::new(Vec::new()),
            enrich_failure: Mutex::new(None),
            routed_models: Mutex::new(Vec::new()),
            routed: Mutex::new(RoutedCalls {
                litellm_model: ROUTED_MODEL.to_owned(),
                api_base: Some(String::from("http://provider.test/v1")),
                api_key: Some(SecretString::from("sk-upstream")),
                timeout_seconds: 600.0_f64,
                extra_headers: None,
                api_version: None,
            }),
            route_failure: Mutex::new(None),
            exchanges: Mutex::new(Vec::new()),
            exchange_routes: Mutex::new(Vec::new()),
            answer: Mutex::new(Ok(UpstreamAnswer {
                status: 201,
                content_type: Some(String::from("application/sdp")),
                body: Bytes::from_static(b"answer"),
            })),
        }
    }
}

impl Fake {
    pub(super) fn events(&self) -> Vec<&'static str> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn routed_models(&self) -> Vec<String> {
        self.routed_models
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn exchanges(&self) -> Vec<RealtimeCallsData> {
        self.exchanges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn exchange_routes(&self) -> Vec<RoutedCalls> {
        self.exchange_routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn facts(&self) -> Vec<RequestFacts> {
        self.facts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn principals(&self) -> Vec<IntakePrincipal> {
        self.principals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn post_failures(&self) -> Vec<RealtimeFailure> {
        self.post_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn post_data(&self) -> Vec<RealtimeCallsData> {
        self.post_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn pre_call_failure(&self, error: ProxyHookError) {
        *self
            .hook_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(error);
    }

    pub(super) fn enrich_failure(&self, failure: RealtimeFailure) {
        *self
            .enrich_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(failure);
    }

    pub(super) fn route_failure(&self, failure: RealtimeFailure) {
        *self
            .route_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(failure);
    }

    pub(super) fn answer(&self, answer: UpstreamAnswer) {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) = Ok(answer);
    }

    pub(super) fn dispatch_failure(&self, failure: RealtimeFailure) {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) = Err(failure);
    }

    fn record(&self, event: &'static str) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }
}

#[async_trait]
impl RealtimeCallsEnrich for Fake {
    async fn enrich(
        &self,
        fields: RequestData,
        facts: &RequestFacts,
        principal: &IntakePrincipal,
    ) -> Result<RequestData, RealtimeFailure> {
        self.record("enrich");
        self.enriched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(fields.clone());
        self.facts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(facts.clone());
        self.principals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(principal.clone());
        let recorded = self
            .enrich_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        recorded.map_or_else(
            || {
                let mut enriched = fields;
                enriched.insert(String::from("enriched"), Json::Text(String::from("yes")));
                Ok(enriched)
            },
            Err,
        )
    }
}

#[async_trait]
impl RealtimeCallsHooks for Fake {
    async fn pre_call(&self, data: RealtimeCallsData) -> Result<RealtimeCallsData, ProxyHookError> {
        self.record("pre_call");
        self.hook_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(data.clone());
        let recorded = self
            .hook_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        recorded.map_or_else(
            || {
                let mut hooked = data;
                hooked
                    .fields
                    .insert(String::from("pre_called"), Json::Text(String::from("yes")));
                Ok(hooked)
            },
            Err,
        )
    }

    async fn post_call_failure(&self, data: &RealtimeCallsData, failure: &RealtimeFailure) {
        self.record("post_call_failure");
        self.post_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(data.clone());
        self.post_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(failure.clone());
    }
}

#[async_trait]
impl RealtimeCallsRouting for Fake {
    async fn route(&self, model: &str) -> Result<RoutedCalls, RealtimeFailure> {
        self.record("route");
        self.routed_models
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model.to_owned());
        let recorded = self
            .route_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        recorded.map_or_else(
            || {
                Ok(self
                    .routed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone())
            },
            Err,
        )
    }
}

#[async_trait]
impl RealtimeCallsDispatch for Fake {
    async fn exchange(
        &self,
        exchange: RealtimeCallsExchange<'_>,
    ) -> Result<UpstreamAnswer, RealtimeFailure> {
        self.record("dispatch");
        self.exchanges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(exchange.data.clone());
        self.exchange_routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(exchange.routed.clone());
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(super) fn fake() -> Arc<Fake> {
    Arc::new(Fake::default())
}

pub(super) fn services(fake: &Arc<Fake>) -> Arc<RealtimeCallsServices> {
    services_with_limit(fake, |_request| 16 * 1024 * 1024)
}

// A small injected cap, so the order checks do not allocate an ordinary-size body.
pub(super) fn small_body_services(fake: &Arc<Fake>) -> Arc<RealtimeCallsServices> {
    services_with_limit(fake, |_request| 8)
}

fn services_with_limit(
    fake: &Arc<Fake>,
    body_limit: fn(&Request<Body>) -> usize,
) -> Arc<RealtimeCallsServices> {
    let enrich: Arc<dyn RealtimeCallsEnrich> = Arc::<Fake>::clone(fake);
    let hooks: Arc<dyn RealtimeCallsHooks> = Arc::<Fake>::clone(fake);
    let routing: Arc<dyn RealtimeCallsRouting> = Arc::<Fake>::clone(fake);
    let dispatch: Arc<dyn RealtimeCallsDispatch> = Arc::<Fake>::clone(fake);
    Arc::new(RealtimeCallsServices {
        signing_key: Some(salt()),
        now: || NOW,
        body_limit,
        enrich,
        hooks,
        routing,
        dispatch,
    })
}

pub(super) fn app(services: &Arc<RealtimeCallsServices>) -> Router {
    router(Arc::clone(services))
}

// The proxy mints a standard token with the salt key both sides decrypt with.
pub(super) fn standard_token() -> String {
    mint(r#"{"v":"realtime_v1","ephemeral_key":"ep-test","model_id":"allowed"}"#)
}

pub(super) fn standard_authorization() -> String {
    let token = standard_token();
    format!("Bearer {token}")
}

pub(super) fn setup() -> (Arc<Fake>, Router, String) {
    let fake = fake();
    let application = app(&services(&fake));
    let authorization = standard_authorization();
    (fake, application, authorization)
}

pub(super) fn salt() -> SecretString {
    SecretString::from(SALT.to_owned())
}

pub(super) fn mint(plaintext: &str) -> String {
    let cipher = StoredCipher {
        settings: CipherSettings {
            signing_key: Some(salt()),
            algorithm: Algorithm::Aes256Gcm,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    let stored: StoredValue<()> = StoredValue::Text(SecretString::from(plaintext.to_owned()));
    let sealed = cipher.encrypt_value(stored, None).unwrap();
    let StoredValue::Text(text) = sealed else {
        panic!("a text value stays text");
    };
    text.expose_secret().to_owned()
}

// The one request every test builds: a POST with an optional Authorization and content type.
pub(super) struct RequestSpec<'request> {
    pub uri: &'request str,
    pub authorization: Option<&'request str>,
    pub content_type: Option<&'request str>,
    pub body: &'request [u8],
}

pub(super) async fn call(app: &Router, request: RequestSpec<'_>) -> Response {
    let mut builder = Request::builder().method("POST").uri(request.uri);
    if let Some(value) = request.authorization {
        builder = builder.header(header::AUTHORIZATION, value);
    }
    if let Some(value) = request.content_type {
        builder = builder.header(header::CONTENT_TYPE, value);
    }
    let built = builder.body(Body::from(request.body.to_vec())).unwrap();
    app.clone().oneshot(built).await.unwrap()
}

pub(super) async fn sdp_call(
    app: &Router,
    uri: &str,
    authorization: Option<&str>,
    content_type: Option<&str>,
) -> Response {
    call(
        app,
        RequestSpec {
            uri,
            authorization,
            content_type,
            body: SDP,
        },
    )
    .await
}

pub(super) async fn standard_sdp_call(app: &Router, uri: &str) -> Response {
    let authorization = standard_authorization();
    sdp_call(app, uri, Some(&authorization), None).await
}

pub(super) async fn read(response: Response) -> (StatusCode, HeaderMap, Bytes) {
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, body)
}

pub(super) fn content_type(headers: &HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}
