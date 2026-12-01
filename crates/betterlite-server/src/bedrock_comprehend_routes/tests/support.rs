use std::collections::BTreeMap;
use std::mem;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::dev_auth_mode::AuthModeFlags;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::embedding_call::Clock;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_bedrock::signing::json_post::{JsonPost, sign_aws_json_post};
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::{JsonObject, ParsedBody, RequestBodyInput};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::error::LookupError;
use indexmap::IndexMap;
use secrecy::SecretString;
use tower::ServiceExt as _;

use crate::api::proxy_endpoint_support::ModelNameCatalog;
use crate::auth_context::testing::master_caller;
use crate::bedrock_llm_route::{BedrockRouter, CountTokensBackend, CountTokensFailure};
use crate::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use crate::passthrough_route_factory::state::PassThroughState;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::models::RouterModels;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;

use super::super::ports::{AwsCredentials, CallerFilterSettings};
use super::super::{BedrockComprehendDeps, router};

const FROZEN_UNIX_SECONDS: u64 = 1_700_000_000;

pub(super) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

pub(super) fn json_object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(super) fn compact(text: &str) -> String {
    serde_json::to_string(&json(text)).unwrap()
}

pub(super) fn frozen_now() -> SystemTime {
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(FROZEN_UNIX_SECONDS))
        .unwrap()
}

pub(super) fn test_credentials() -> Credentials {
    Credentials {
        access_key_id: SecretString::from("AKIDEXAMPLE"),
        secret_access_key: SecretString::from("secret"),
        session_token: Some(SecretString::from("session")),
    }
}

pub(super) fn signed_directly(
    service: &str,
    region: Option<&str>,
    url: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> AwsSignedRequest {
    let owned: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let credentials = test_credentials();
    sign_aws_json_post(JsonPost {
        service_name: service,
        region,
        url,
        body,
        headers: &owned,
        credentials: &credentials,
        now: frozen_now(),
    })
    .unwrap()
}

pub(super) fn signed_headers(signed: &AwsSignedRequest) -> BTreeMap<String, String> {
    signed
        .headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect()
}

pub(super) fn caller_key() -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert(
        String::from("api_key"),
        JsonData::String(String::from("sk-caller")),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn serialized(key: &UserAPIKeyAuth) -> String {
    serde_json::to_string(key).unwrap()
}

pub(super) fn with_key(mut request: Request, key: &UserAPIKeyAuth) -> Request {
    let mut context = master_caller();
    context.principal.source_key = SourceKey(Some(key.clone()));
    request.extensions_mut().insert(context);
    request
}

// the auth stage caches the parsed body in this extension; a None cache means it left the stream unread
pub(super) fn with_body_input(mut request: Request, cached: Option<ParsedBody>) -> Request {
    let input = RequestBodyInput {
        method: request.method().as_str().to_owned(),
        route_path: request.uri().path().to_owned(),
        headers: BTreeMap::from([(
            String::from("content-type"),
            String::from("application/json"),
        )]),
        query_params: BTreeMap::new(),
        body: br#"{"marker":"extension"}"#.to_vec(),
        client_requested_model: None,
        cached_body: cached,
        form_fields: None,
    };
    request.extensions_mut().insert(input);
    request
}

pub(super) fn request(method: &str, uri: &str, body: &str) -> Request {
    request_with(method, uri, body, &[])
}

pub(super) fn request_with(
    method: &str,
    uri: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> Request {
    let has_content_type = headers
        .iter()
        .any(|(name, _value)| name.eq_ignore_ascii_case("content-type"));
    let mut builder = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri);
    if !has_content_type {
        builder = builder.header("content-type", "application/json");
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from(body.to_owned())).unwrap()
}

pub(super) async fn send(app: &Router, request: Request) -> Response {
    app.clone().oneshot(request).await.unwrap()
}

pub(super) async fn body_json(response: Response) -> JsonValue {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

pub(super) async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

pub(super) async fn assert_detail(response: Response, status: StatusCode, detail: &str) {
    assert_eq!(response.status(), status);
    let body = body_json(response).await;
    assert_eq!(body.get("detail").and_then(JsonValue::as_str), Some(detail));
}

#[derive(Clone)]
pub(super) struct SeenRoute {
    pub(super) endpoint: String,
    pub(super) target: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) streaming: Option<bool>,
    pub(super) provider: Option<String>,
    pub(super) state: Option<PassThroughState>,
    pub(super) body: Vec<u8>,
    pub(super) method: String,
    pub(super) auth: String,
    pub(super) subpath: Option<String>,
}

pub(super) struct FakeRoutes {
    seen: Mutex<Vec<SeenRoute>>,
    failure: Mutex<Option<ProxyException>>,
}

impl FakeRoutes {
    fn new() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            failure: Mutex::new(None),
        }
    }

    pub(super) fn seen(&self) -> Vec<SeenRoute> {
        self.seen.lock().unwrap().clone()
    }

    pub(super) fn fail_with(&self, exception: ProxyException) {
        *self.failure.lock().unwrap() = Some(exception);
    }
}

fn header_pairs(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut pairs = BTreeMap::new();
    for (name, value) in headers {
        pairs.insert(name.as_str().to_owned(), value.to_str().unwrap().to_owned());
    }
    pairs
}

#[async_trait]
impl PassThroughRoutes for FakeRoutes {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        let failure = self.failure.lock().unwrap().clone();
        if let Some(exception) = failure {
            return Err(Box::new(exception));
        }
        let EndpointCall {
            request,
            auth,
            subpath,
            ..
        } = call;
        let state = request.extensions().get::<PassThroughState>().cloned();
        let method = request.method().as_str().to_owned();
        let bytes = to_bytes(mem::take(request.body_mut()), usize::MAX)
            .await
            .unwrap();
        self.seen.lock().unwrap().push(SeenRoute {
            endpoint: params.endpoint,
            target: params.target,
            headers: header_pairs(&params.custom_headers),
            streaming: params.is_streaming_request,
            provider: params.custom_llm_provider,
            state,
            body: bytes.to_vec(),
            method,
            auth: serialized(auth),
            subpath: subpath.map(str::to_owned),
        });
        Ok(Response::builder()
            .status(StatusCode::OK)
            .body(Body::from("relayed"))
            .unwrap())
    }
}

#[derive(Clone)]
pub(super) struct ProcessedCall {
    pub(super) record: IndexMap<String, JsonValue>,
    pub(super) model: Option<String>,
    pub(super) router: bool,
    pub(super) method: String,
    pub(super) auth: String,
}

pub(super) struct FakeProcessor {
    calls: Mutex<Vec<ProcessedCall>>,
}

impl FakeProcessor {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<ProcessedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl PassthroughProcessor<UserAPIKeyAuth, Arc<dyn BedrockRouter>> for FakeProcessor {
    type Error = String;

    async fn process_passthrough(
        &self,
        call: PassthroughCall<UserAPIKeyAuth, Arc<dyn BedrockRouter>>,
    ) -> Result<Response, String> {
        self.calls.lock().unwrap().push(ProcessedCall {
            record: call.record,
            model: call.model,
            router: call.router.is_some(),
            method: call.request.method.as_str().to_owned(),
            auth: serialized(&call.key),
        });
        Ok(Response::builder()
            .status(StatusCode::ACCEPTED)
            .header("x-processor", "yes")
            .body(Body::from("processed"))
            .unwrap())
    }
}

pub(super) struct FakeTokens;

#[async_trait]
impl CountTokensBackend for FakeTokens {
    async fn handle_count_tokens_request(
        &self,
        _request_data: &JsonObject,
        _litellm_params: &IndexMap<String, JsonValue>,
        _resolved_model: &str,
    ) -> Result<JsonValue, CountTokensFailure> {
        Err(CountTokensFailure::Other(String::from("not used")))
    }
}

#[derive(Clone)]
pub(super) struct FakeRouter;

impl ModelNameCatalog for FakeRouter {
    fn model_names(&self) -> Result<Vec<String>, LookupError> {
        Ok(Vec::new())
    }
}

impl RouterModels for FakeRouter {
    fn group_deployments(&self, _group: &str) -> Result<Vec<DeploymentSpec>, LookupError> {
        Ok(Vec::new())
    }
}

pub(super) struct FakeCredentials {
    regions: Mutex<Vec<Option<String>>>,
}

impl FakeCredentials {
    fn new() -> Self {
        Self {
            regions: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn regions(&self) -> Vec<Option<String>> {
        self.regions.lock().unwrap().clone()
    }
}

#[async_trait]
impl AwsCredentials for FakeCredentials {
    async fn credentials(&self, region: Option<&str>) -> Result<Credentials, CredentialError> {
        self.regions.lock().unwrap().push(region.map(str::to_owned));
        Ok(test_credentials())
    }
}

pub(super) struct FrozenClock;

impl Clock for FrozenClock {
    fn now(&self) -> SystemTime {
        frozen_now()
    }
}

pub(super) struct Harness {
    pub(super) app: Router,
    pub(super) processor: Arc<FakeProcessor>,
    pub(super) routes: Arc<FakeRoutes>,
    pub(super) credentials: Arc<FakeCredentials>,
}

impl Harness {
    pub(super) fn new() -> Self {
        Self::with(&[], "{}", None)
    }

    pub(super) fn with(
        environment: &[(&str, &str)],
        settings: &str,
        master_key: Option<&str>,
    ) -> Self {
        let processor = Arc::new(FakeProcessor::new());
        let routes = Arc::new(FakeRoutes::new());
        let credentials = Arc::new(FakeCredentials::new());
        let environment_map: BTreeMap<String, String> = environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let processor_port = Arc::clone(&processor);
        let routes_port = Arc::clone(&routes);
        let credentials_port = Arc::clone(&credentials);
        let deps: BedrockComprehendDeps<String> = BedrockComprehendDeps {
            processor: processor_port,
            router: Some(Arc::new(FakeRouter)),
            tokens: Arc::new(FakeTokens),
            routes: routes_port,
            credentials: credentials_port,
            signing: Arc::new(AwsSigningExecutor::default()),
            clock: Arc::new(FrozenClock),
            environment: Arc::new(environment_map),
            general_settings: serde_json::from_str(settings).unwrap(),
            filters: CallerFilterSettings {
                master_key: master_key.map(|key| SecretString::from(key.to_owned())),
                auth_mode: AuthModeFlags::default(),
                custom_auth_configured: false,
                litellm_key_header_name: None,
                endpoint_headers: Vec::new(),
            },
        };
        Self {
            app: router(Arc::new(deps)),
            processor,
            routes,
            credentials,
        }
    }
}

pub(super) fn state_custom(state: &PassThroughState) -> JsonValue {
    JsonValue::Object(state.custom_body.clone().unwrap())
}

pub(super) fn state_raw(state: &PassThroughState) -> Vec<u8> {
    state.raw_body.clone().unwrap().to_vec()
}
