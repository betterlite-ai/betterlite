use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_core::api::request_body::{ErrorFacts, JsonObject};
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use indexmap::IndexMap;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_azure_milvus::{
    AccessError, AzureMilvusDeps, AzureRelayCall, AzureRouterPort, BodyError, ProviderError,
    RequestBodyPort, VectorAccessPort, VectorProvider, VectorProviderPort, VectorRegistryPort,
    VectorStoreIndex, VectorStoreParams, azure_milvus_router,
};
use crate::passthrough_openai_routes::ports::{PassThroughRoutePort, RouteCall, RouteParams};
use crate::passthrough_openai_routes::tests::testing::{credentials, user_key};

pub(crate) const AZURE_BASE: &str = "https://azure.test";
pub(crate) const AZURE_KEY: &str = "sk-azure-key";
pub(crate) const MILVUS_BASE: &str = "https://milvus.test";
pub(crate) const MALFORMED_BODY_MESSAGE: &str = "the request body is not valid JSON";

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn user() -> UserAPIKeyAuth {
    user_key().expect("the test key builds")
}

fn build(method: &str, uri: &str, body: Body) -> Request {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(body)
        .expect("the test request builds")
}

pub(crate) fn request(method: &str, uri: &str) -> Request {
    build(method, uri, Body::empty())
}

pub(crate) fn authenticated(method: &str, uri: &str) -> Request {
    let mut built = request(method, uri);
    built.extensions_mut().insert(user());
    built
}

pub(crate) fn body_request(
    method: &str,
    uri: &str,
    content_type: Option<&str>,
    text: &str,
) -> Request {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = content_type {
        builder = builder.header(header::CONTENT_TYPE, value);
    }
    let mut request = builder
        .body(Body::from(text.to_owned()))
        .expect("the test request builds");
    request.extensions_mut().insert(user());
    request
}

pub(crate) fn json(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the test body parses")
}

pub(crate) fn internal_body_error(message: &str) -> BodyError {
    BodyError {
        message: message.to_owned(),
        facts: None,
    }
}

pub(crate) fn malformed_body(message: &str) -> BodyError {
    BodyError {
        message: message.to_owned(),
        facts: Some(ErrorFacts {
            status: 400,
            error_type: "invalid_request_error",
            param: "request_body",
            code: "400",
        }),
    }
}

pub(crate) fn store(name: &str, params: &str) -> ManagedVectorStore {
    let record = LiteLlmManagedVectorStore {
        vector_store_name: Some(name.to_owned()),
        litellm_params: Some(serde_json::from_str(params).expect("the test params parse")),
        // ast-grep-ignore: no-default-struct-update - the fixture overrides only the fields the test sets
        ..LiteLlmManagedVectorStore::default()
    };
    ManagedVectorStore(record)
}

pub(crate) fn azure_store() -> ManagedVectorStore {
    store(
        "azure-store",
        r#"{"api_key":"search-key","api_base":"https://search.test"}"#,
    )
}

pub(crate) fn milvus_store() -> ManagedVectorStore {
    store("milvus-store", r#"{"api_key":"milvus-key"}"#)
}

pub(crate) async fn send(fakes: &Fakes, request: Request) -> Response {
    let router: Router = azure_milvus_router(fakes.deps());
    router.oneshot(request).await.expect("the router answers")
}

pub(crate) async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    String::from_utf8(bytes.to_vec()).expect("the response body is text")
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    message: String,
}

#[derive(Deserialize)]
struct DetailEnvelope {
    detail: String,
}

#[derive(Deserialize)]
struct NestedDetailEnvelope {
    detail: NestedDetail,
}

#[derive(Deserialize)]
struct NestedDetail {
    error: String,
}

pub(crate) async fn error_message(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let text = body_text(response).await;
    let envelope: ErrorEnvelope = serde_json::from_str(&text).expect("the error body parses");
    (status, envelope.error.message)
}

pub(crate) async fn detail_message(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let text = body_text(response).await;
    let envelope: DetailEnvelope = serde_json::from_str(&text).expect("the detail body parses");
    (status, envelope.detail)
}

pub(crate) async fn detail_error(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let text = body_text(response).await;
    let envelope: NestedDetailEnvelope =
        serde_json::from_str(&text).expect("the nested detail body parses");
    (status, envelope.detail.error)
}

#[derive(Deserialize)]
struct RequestBodyFailureEnvelope {
    error: RequestBodyFailure,
}

#[derive(Deserialize)]
struct RequestBodyFailure {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: String,
    code: String,
}

pub(crate) async fn assert_request_body_failure(response: Response, message: &str) {
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = body_text(response).await;
    let envelope: RequestBodyFailureEnvelope =
        serde_json::from_str(&text).expect("the request body failure parses");
    assert_eq!(envelope.error.message, message);
    assert_eq!(envelope.error.error_type, "invalid_request_error");
    assert_eq!(envelope.error.param, "request_body");
    assert_eq!(envelope.error.code, "400");
}

#[derive(Default)]
pub(crate) struct FakeRegistry {
    pub(crate) has_index_registry: bool,
    pub(crate) has_store_registry: bool,
    pub(crate) index_names: BTreeSet<String>,
    pub(crate) indexes: BTreeMap<String, VectorStoreIndex>,
    pub(crate) stores: BTreeMap<String, ManagedVectorStore>,
}

impl FakeRegistry {
    pub(crate) fn with_index(index: &str, store: ManagedVectorStore) -> Self {
        let mut registry = Self {
            has_index_registry: true,
            has_store_registry: true,
            // ast-grep-ignore: no-default-struct-update - the fixture overrides only the fields the test sets
            ..Self::default()
        };
        let store_name = store.0.vector_store_name.clone().unwrap_or_default();
        registry.index_names.insert(index.to_owned());
        registry.indexes.insert(
            index.to_owned(),
            VectorStoreIndex {
                vector_store_name: store_name.clone(),
                vector_store_index: format!("{index}-physical"),
            },
        );
        registry.stores.insert(store_name, store);
        registry
    }
}

impl VectorRegistryPort for FakeRegistry {
    fn has_index_registry(&self) -> bool {
        self.has_index_registry
    }

    fn has_store_registry(&self) -> bool {
        self.has_store_registry
    }

    fn is_index(&self, name: &str) -> bool {
        self.index_names.contains(name)
    }

    fn index_by_name(&self, name: &str) -> Option<VectorStoreIndex> {
        self.indexes.get(name).cloned()
    }

    fn store_by_name(&self, vector_store_name: &str) -> Option<ManagedVectorStore> {
        self.stores.get(vector_store_name).cloned()
    }
}

#[derive(Default)]
pub(crate) struct FakeAccess {
    pub(crate) admin_error: Option<AccessError>,
    pub(crate) index_error: Option<AccessError>,
    pub(crate) store_error: Option<AccessError>,
    pub(crate) calls: Mutex<Vec<String>>,
}

impl FakeAccess {
    pub(crate) fn calls(&self) -> Vec<String> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl VectorAccessPort for FakeAccess {
    async fn assert_store_access(
        &self,
        store: &ManagedVectorStore,
        _key: &UserAPIKeyAuth,
    ) -> Result<(), AccessError> {
        let name = store.0.vector_store_name.clone().unwrap_or_default();
        lock(&self.calls).push(format!("store:{name}"));
        self.store_error
            .as_ref()
            .map_or(Ok(()), |error| Err(error.clone()))
    }

    fn check_index_endpoint(
        &self,
        provider: VectorProvider,
        index_name: &str,
        _request: &Request,
        _key: &UserAPIKeyAuth,
    ) -> Result<(), AccessError> {
        lock(&self.calls).push(format!("index:{provider:?}:{index_name}"));
        self.index_error
            .as_ref()
            .map_or(Ok(()), |error| Err(error.clone()))
    }

    fn assert_admin_for_index_create(&self, _key: &UserAPIKeyAuth) -> Result<(), AccessError> {
        lock(&self.calls).push("admin".to_owned());
        self.admin_error
            .as_ref()
            .map_or(Ok(()), |error| Err(error.clone()))
    }
}

pub(crate) struct FakeProvider {
    pub(crate) configured: Vec<VectorProvider>,
    pub(crate) azure_headers: Result<IndexMap<String, String>, ProviderError>,
    pub(crate) milvus_headers: Result<IndexMap<String, String>, ProviderError>,
    pub(crate) milvus_base: Result<String, ProviderError>,
    pub(crate) target_error: Option<ProviderError>,
}

impl Default for FakeProvider {
    fn default() -> Self {
        Self {
            configured: vec![VectorProvider::Milvus, VectorProvider::AzureAi],
            azure_headers: Ok(IndexMap::from([(
                "api-key".to_owned(),
                "search-key".to_owned(),
            )])),
            milvus_headers: Ok(IndexMap::from([(
                "Authorization".to_owned(),
                "Bearer milvus-key".to_owned(),
            )])),
            milvus_base: Ok(MILVUS_BASE.to_owned()),
            target_error: None,
        }
    }
}

#[async_trait]
impl VectorProviderPort for FakeProvider {
    fn has_config(&self, provider: VectorProvider) -> bool {
        self.configured.contains(&provider)
    }

    fn auth_headers(
        &self,
        provider: VectorProvider,
        _litellm_params: &VectorStoreParams,
    ) -> Result<IndexMap<String, String>, ProviderError> {
        match provider {
            VectorProvider::AzureAi => self.azure_headers.clone(),
            VectorProvider::Milvus => self.milvus_headers.clone(),
        }
    }

    async fn complete_url(
        &self,
        _provider: VectorProvider,
        _litellm_params: &VectorStoreParams,
    ) -> Result<String, ProviderError> {
        self.milvus_base.clone()
    }

    fn target_url(&self, base: &str, endpoint: &str) -> Result<String, ProviderError> {
        self.target_error.as_ref().map_or_else(
            || Ok(format!("{}/{endpoint}", base.trim_end_matches('/'))),
            |error| Err(error.clone()),
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Routing {
    pub(crate) model: String,
    pub(crate) endpoint: String,
    pub(crate) body: JsonObject,
    pub(crate) streaming: bool,
    pub(crate) ping: Option<PingSetting>,
}

#[derive(Default)]
pub(crate) struct FakeRouter {
    pub(crate) models: Vec<String>,
    pub(crate) served: BTreeMap<String, Vec<String>>,
    pub(crate) streaming: bool,
    calls: Mutex<Vec<String>>,
    relays: Mutex<Vec<Routing>>,
}

impl FakeRouter {
    pub(crate) fn new(models: &[&str]) -> Self {
        let mut router = Self::default();
        router
            .models
            .extend(models.iter().map(|model| (*model).to_owned()));
        router
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        lock(&self.calls).clone()
    }

    pub(crate) fn relays(&self) -> Vec<Routing> {
        lock(&self.relays).clone()
    }
}

#[async_trait]
impl AzureRouterPort for FakeRouter {
    fn uses_router_model(&self, model: &str) -> bool {
        lock(&self.calls).push(format!("uses:{model}"));
        self.models.iter().any(|known| known == model)
    }

    fn is_streaming(&self, _body: &JsonObject) -> bool {
        self.streaming
    }

    fn models_served_by_group(&self, model: &str) -> Vec<String> {
        lock(&self.calls).push(format!("served:{model}"));
        self.served.get(model).cloned().unwrap_or_default()
    }

    async fn relay(&self, call: AzureRelayCall) -> Response {
        lock(&self.relays).push(Routing {
            model: call.model,
            endpoint: call.endpoint,
            body: call.body,
            streaming: call.streaming,
            ping: call.ping_interval_seconds,
        });
        (StatusCode::OK, "relayed by the router").into_response()
    }
}

#[derive(Clone)]
pub(crate) struct StoredBody(pub(crate) JsonObject);

pub(crate) struct FakeBody {
    pub(crate) body: Result<JsonObject, BodyError>,
    reads: Mutex<usize>,
    stored: Mutex<Vec<JsonObject>>,
}

impl FakeBody {
    pub(crate) fn new(body: JsonObject) -> Self {
        Self {
            body: Ok(body),
            reads: Mutex::new(0),
            stored: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn error(failure: BodyError) -> Self {
        Self {
            body: Err(failure),
            reads: Mutex::new(0),
            stored: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn reads(&self) -> usize {
        *lock(&self.reads)
    }

    pub(crate) fn stored(&self) -> Vec<JsonObject> {
        lock(&self.stored).clone()
    }
}

#[async_trait]
impl RequestBodyPort for FakeBody {
    async fn request_body(&self, _request: &mut Request) -> Result<JsonObject, BodyError> {
        let mut reads = lock(&self.reads);
        *reads = reads.saturating_add(1);
        drop(reads);
        self.body.clone()
    }

    fn set_parsed_body(&self, request: &mut Request, body: &JsonObject) {
        lock(&self.stored).push(body.clone());
        request.extensions_mut().insert(StoredBody(body.clone()));
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Forwarded {
    pub(crate) endpoint: String,
    pub(crate) target: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) streaming: bool,
    pub(crate) provider: Option<String>,
    pub(crate) request_uri: String,
    pub(crate) body: Option<JsonObject>,
}

pub(crate) struct RecordingForward {
    routes: Mutex<Vec<Forwarded>>,
}

impl RecordingForward {
    pub(crate) fn new() -> Self {
        Self {
            routes: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn routes(&self) -> Vec<Forwarded> {
        lock(&self.routes).clone()
    }
}

impl Default for RecordingForward {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PassThroughRoutePort for RecordingForward {
    async fn call_route(&self, params: RouteParams, call: RouteCall<'_>) -> Response {
        let mut headers: Vec<(String, String)> = params
            .custom_headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|text| (name.as_str().to_owned(), text.to_owned()))
            })
            .collect();
        headers.sort();
        let body = call
            .request
            .extensions()
            .get::<StoredBody>()
            .map(|stored| stored.0.clone());
        lock(&self.routes).push(Forwarded {
            endpoint: params.endpoint,
            target: params.target,
            headers,
            streaming: params.is_streaming_request,
            provider: params.custom_llm_provider,
            request_uri: call.request.uri().to_string(),
            body,
        });
        (StatusCode::CREATED, "relayed").into_response()
    }
}

pub(crate) struct Fakes {
    pub(crate) handler: Arc<RecordingForward>,
    pub(crate) registry: Arc<FakeRegistry>,
    pub(crate) access: Arc<FakeAccess>,
    pub(crate) provider: Arc<FakeProvider>,
    pub(crate) router: Option<Arc<FakeRouter>>,
    pub(crate) body: Arc<FakeBody>,
    pub(crate) credentials: Arc<SharedEndpointRouter>,
    pub(crate) ping: Option<PingSetting>,
}

impl Fakes {
    pub(crate) fn new() -> Self {
        Self {
            handler: Arc::new(RecordingForward::new()),
            registry: Arc::new(FakeRegistry::default()),
            access: Arc::new(FakeAccess::default()),
            provider: Arc::new(FakeProvider::default()),
            router: None,
            body: Arc::new(FakeBody::new(json(r#"{"collectionName":"coll"}"#))),
            credentials: Arc::new(SharedEndpointRouter::from(credentials(&[
                ("AZURE_API_BASE", AZURE_BASE),
                ("AZURE_API_KEY", AZURE_KEY),
            ]))),
            ping: None,
        }
    }

    pub(crate) fn deps(&self) -> AzureMilvusDeps {
        let handler_handle = Arc::clone(&self.handler);
        let handler: Arc<dyn PassThroughRoutePort> = handler_handle;
        let registry_handle = Arc::clone(&self.registry);
        let registry: Arc<dyn VectorRegistryPort> = registry_handle;
        let access_handle = Arc::clone(&self.access);
        let access: Arc<dyn VectorAccessPort> = access_handle;
        let provider_handle = Arc::clone(&self.provider);
        let provider: Arc<dyn VectorProviderPort> = provider_handle;
        let body_handle = Arc::clone(&self.body);
        let body: Arc<dyn RequestBodyPort> = body_handle;
        AzureMilvusDeps {
            handler,
            router: router_port(self.router.as_ref()),
            registry,
            access,
            provider,
            body,
            credentials: Arc::clone(&self.credentials),
            ping_interval_seconds: self.ping.clone(),
        }
    }
}

impl Default for Fakes {
    fn default() -> Self {
        Self::new()
    }
}

fn router_port(router: Option<&Arc<FakeRouter>>) -> Option<Arc<dyn AzureRouterPort>> {
    let concrete = router?;
    let router_handle = Arc::clone(concrete);
    let port: Arc<dyn AzureRouterPort> = router_handle;
    Some(port)
}
