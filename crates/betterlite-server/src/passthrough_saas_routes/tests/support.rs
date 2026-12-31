use std::collections::BTreeMap;
use std::env::current_exe;
use std::process::Command;
use std::str::from_utf8;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::passthrough_request_policies::Settings as PassThroughTimeoutSettings;
use betterlite_config::sections::tinyfish_route::Settings as TinyfishRouteSettings;
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::passthrough_policies::generic_timeout::DEFAULT_TIMEOUT_SECONDS;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use secrecy::SecretString;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::passthrough_saas_routes::deps::{ProviderCredentials, SaasRouteDeps};
use crate::passthrough_saas_routes::router::router;

pub(super) const TEST_KEY: &str = "sk-saas-route";
pub(super) const FACTORY_BODY: &str = "factory-answer";

pub(super) struct TestDeps {
    pub(super) key: Option<&'static str>,
    pub(super) prices: Vec<(&'static str, &'static str)>,
    pub(super) fal_queue_base: Option<&'static str>,
    pub(super) allow_authenticated_runs: bool,
    pub(super) request_timeout: f64,
    pub(super) credentials: Arc<RecordingCredentials>,
    pub(super) routes: Arc<RecordingRoutes>,
    pub(super) price_lookup: Arc<RecordingPrices>,
}

impl Default for TestDeps {
    fn default() -> Self {
        Self {
            key: Some(TEST_KEY),
            prices: Vec::new(),
            fal_queue_base: None,
            allow_authenticated_runs: false,
            request_timeout: DEFAULT_TIMEOUT_SECONDS,
            credentials: Arc::new(RecordingCredentials::default()),
            routes: Arc::new(RecordingRoutes::default()),
            price_lookup: Arc::new(RecordingPrices::default()),
        }
    }
}

impl TestDeps {
    #[must_use]
    pub(super) fn without_key(mut self) -> Self {
        self.key = None;
        self
    }

    #[must_use]
    pub(super) fn with_fal_queue_base(mut self, base: &'static str) -> Self {
        self.fal_queue_base = Some(base);
        self
    }

    #[must_use]
    pub(super) fn allowing_authenticated_runs(mut self) -> Self {
        self.allow_authenticated_runs = true;
        self
    }

    #[must_use]
    pub(super) fn with_request_timeout(mut self, seconds: f64) -> Self {
        self.request_timeout = seconds;
        self
    }

    pub(super) fn app(&self) -> Router {
        self.credentials.set_key(self.key);
        for &(key, body) in &self.prices {
            self.price_lookup.set(key, body);
        }
        let routes: Arc<dyn PassThroughRoutes> = Arc::<RecordingRoutes>::clone(&self.routes);
        let credentials: Arc<dyn ProviderCredentials> =
            Arc::<RecordingCredentials>::clone(&self.credentials);
        let prices: Arc<dyn PriceLookup + Send + Sync> =
            Arc::<RecordingPrices>::clone(&self.price_lookup);
        router(Arc::new(SaasRouteDeps {
            routes,
            credentials,
            prices,
            fal_queue_base: self.fal_queue_base.map(str::to_owned),
            tinyfish_route: TinyfishRouteSettings {
                allow_authenticated_runs: self.allow_authenticated_runs,
            },
            passthrough_timeout: PassThroughTimeoutSettings {
                request_timeout: self.request_timeout,
                bedrock_agent_runtime_disabled: false,
            },
        }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CredentialCall {
    pub(super) provider: String,
    pub(super) region: Option<String>,
}

#[derive(Default)]
pub(super) struct RecordingCredentials {
    key: Mutex<Option<SecretString>>,
    calls: Mutex<Vec<CredentialCall>>,
}

impl RecordingCredentials {
    pub(super) fn set_key(&self, key: Option<&str>) {
        *self.key.lock().unwrap() = key.map(SecretString::from);
    }

    pub(super) fn calls(&self) -> Vec<CredentialCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ProviderCredentials for RecordingCredentials {
    async fn provider_key(
        &self,
        custom_llm_provider: &str,
        region: Option<&str>,
    ) -> Result<Option<SecretString>, SecretLookupError> {
        self.calls.lock().unwrap().push(CredentialCall {
            provider: custom_llm_provider.to_owned(),
            region: region.map(str::to_owned),
        });
        Ok(self.key.lock().unwrap().clone())
    }
}

#[derive(Clone)]
pub(super) struct Recorded {
    pub(super) endpoint: String,
    pub(super) target: String,
    pub(super) headers: HeaderMap,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) is_streaming_request: Option<bool>,
    pub(super) timeout: Option<f64>,
    pub(super) method: String,
    pub(super) uri: String,
    pub(super) auth: String,
    pub(super) subpath: Option<String>,
}

#[derive(Default)]
pub(super) struct RecordingRoutes {
    calls: Mutex<Vec<Recorded>>,
    failure: Mutex<Option<ProxyException>>,
}

impl RecordingRoutes {
    pub(super) fn calls(&self) -> Vec<Recorded> {
        self.calls.lock().unwrap().clone()
    }

    pub(super) fn fail_with(&self, exception: ProxyException) {
        *self.failure.lock().unwrap() = Some(exception);
    }
}

#[async_trait]
impl PassThroughRoutes for RecordingRoutes {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        self.calls.lock().unwrap().push(Recorded {
            endpoint: params.endpoint,
            target: params.target,
            headers: params.custom_headers,
            custom_llm_provider: params.custom_llm_provider,
            is_streaming_request: params.is_streaming_request,
            timeout: params.timeout,
            method: call.request.method().as_str().to_owned(),
            uri: call.request.uri().to_string(),
            auth: serde_json::to_string(call.auth).expect("the key serializes"),
            subpath: call.subpath.map(str::to_owned),
        });
        let failure = self.failure.lock().unwrap().clone();
        if let Some(exception) = failure {
            return Err(Box::new(exception));
        }
        Ok(Response::builder()
            .status(StatusCode::ACCEPTED)
            .header("x-factory", "called")
            .body(Body::from(FACTORY_BODY))
            .expect("the fake answer builds"))
    }
}

#[derive(Default)]
pub(super) struct RecordingPrices {
    entries: Mutex<BTreeMap<String, PriceRecord>>,
}

impl RecordingPrices {
    pub(super) fn set(&self, key: &str, body: &str) {
        let record: PriceRecord = serde_json::from_str(body).expect("the entry is a price record");
        self.entries.lock().unwrap().insert(key.to_owned(), record);
    }
}

impl PriceLookup for RecordingPrices {
    fn effective_model_info(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        None
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.entries.lock().unwrap().get(key).cloned()
    }

    fn effective_priced_model(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        None
    }
}

pub(super) fn request(
    method: &str,
    uri: &str,
    content_type: Option<&str>,
    body: &[u8],
    host: Option<&str>,
) -> Request {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(authority) = host {
        builder = builder.header(header::HOST, authority);
    }
    if let Some(media_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, media_type);
    }
    let mut built = builder
        .body(Body::from(body.to_vec()))
        .expect("the request builds");
    built.extensions_mut().insert(authenticated());
    built
        .extensions_mut()
        .insert(body_input(method, uri, content_type, body));
    built
}

// a route reached without the auth stage's buffered body, so the route reads the stream itself
pub(super) fn without_cached_body(mut request: Request) -> Request {
    let _cached = request.extensions_mut().remove::<RequestBodyInput>();
    request
}

pub(super) async fn call(app: &Router, request: Request) -> (StatusCode, Bytes) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    (status, body)
}

pub(super) fn json_body(body: &Bytes) -> Json {
    serde_json::from_slice(body).expect("the response body is JSON")
}

pub(super) fn detail_text(body: &Bytes) -> String {
    let Json::Object(fields) = json_body(body) else {
        panic!("the body is not a detail object");
    };
    match fields.get("detail") {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => panic!("the body carries no detail text"),
    }
}

#[derive(serde::Deserialize)]
struct ErrorEnvelope {
    error: ErrorPayload,
}

#[derive(serde::Deserialize)]
struct ErrorPayload {
    message: String,
}

pub(super) fn error_message(body: &Bytes) -> String {
    serde_json::from_slice::<ErrorEnvelope>(body)
        .expect("the body is an error object")
        .error
        .message
}

pub(super) fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

pub(super) fn text(body: &Bytes) -> String {
    str::from_utf8(body).expect("the body is text").to_owned()
}

pub(super) fn auth_json() -> String {
    serde_json::to_string(&key()).expect("the key serializes")
}

// The child run sees the variable in its own environment, which the parent process cannot set for the resolver.
pub(super) fn rerun_test_with_environment(test: &str, variable: &str, value: &str, marker: &str) {
    let child = Command::new(current_exe().expect("the test binary path"))
        .args(["--exact", test, "--nocapture"])
        .env(marker, "1")
        .env(variable, value)
        .output()
        .expect("the test binary starts");
    let stdout = from_utf8(&child.stdout).expect("the child output is utf8");
    assert!(child.status.success(), "{child:?}");
    assert!(stdout.contains(marker), "{child:?}");
}

fn authenticated() -> AuthContext {
    let mut context = master_caller();
    context.principal.source_key = SourceKey(Some(key()));
    context
}

fn key() -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert("api_key".to_owned(), JsonData::String(TEST_KEY.to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key builds")
}

fn body_input(
    method: &str,
    uri: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> RequestBodyInput {
    let mut headers = BTreeMap::new();
    if let Some(value) = content_type {
        headers.insert("content-type".to_owned(), value.to_owned());
    }
    let route_path = uri.split_once('?').map_or(uri, |(path, _query)| path);
    RequestBodyInput {
        method: method.to_owned(),
        route_path: route_path.to_owned(),
        headers,
        query_params: BTreeMap::new(),
        body: body.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    }
}
