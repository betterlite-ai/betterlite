use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::mem;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::header::{HeaderName, HeaderValue};
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::dev_auth_mode::AuthModeFlags;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::source::CatalogStore;
use betterlite_vertex::credential_sources::sdk::SystemClock;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use betterlite_vertex::token_cache::state::TokenState;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::super::deps::{
    RelayError, StoreAccessError, VertexAuthParts, VertexCredentialLookup, VertexKeyAuth,
    VertexRelay, VertexRelayCall, VertexResolution, VertexRouteDeps, VertexStoreAccess,
};
use super::super::vertex_routes_router;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::pass_through_credentials::VertexPassThroughCredentials;
use crate::passthrough_route_factory::state::PassThroughState;
use crate::vertex_passthrough_auth::router_model::{
    Deployment, LookupError, VertexDeploymentLookup,
};

pub(crate) const VERTEX_CREDENTIAL: &str = "caller-google-key";

// the port calls in the order the route made them
#[derive(Clone, Default)]
pub(crate) struct Events(Arc<Mutex<Vec<String>>>);

impl Events {
    fn push(&self, event: String) {
        self.0.lock().unwrap().push(event);
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

pub(crate) fn caller(stored_api_key: Option<&str>) -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(stored) = stored_api_key {
        fields.insert("api_key".to_owned(), JsonData::String(stored.to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn fingerprint(auth: &UserAPIKeyAuth) -> String {
    serde_json::to_string(auth).unwrap()
}

pub(crate) struct FakeKeyAuth {
    events: Events,
    rejection: Mutex<Option<String>>,
}

impl FakeKeyAuth {
    pub(crate) fn reject(&self, detail: &str) {
        self.rejection.lock().unwrap().replace(detail.to_owned());
    }
}

#[async_trait]
impl VertexKeyAuth for FakeKeyAuth {
    async fn authenticate(
        &self,
        api_key: &SecretString,
        _request: &mut Request,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.events.push(format!("key:{}", api_key.expose_secret()));
        let rejection = self.rejection.lock().unwrap().clone();
        if let Some(detail) = rejection {
            return Err(AuthFailure::Http {
                detail,
                param: None,
                status_code: 401,
                invalid_virtual_key: false,
            });
        }
        let auth = caller(Some("sk-stored"));
        self.events
            .push(format!("key-accepted:{}", fingerprint(&auth)));
        Ok(auth)
    }
}

#[derive(Default)]
struct StoreState {
    store: Option<ManagedVectorStore>,
    lookup_fails: bool,
    denies: bool,
}

pub(crate) struct FakeStore {
    events: Events,
    state: Mutex<StoreState>,
}

impl FakeStore {
    pub(crate) fn found(&self, store: ManagedVectorStore) {
        self.state.lock().unwrap().store = Some(store);
    }

    pub(crate) fn lookup_fails(&self) {
        self.state.lock().unwrap().lookup_fails = true;
    }

    pub(crate) fn denies(&self) {
        self.state.lock().unwrap().denies = true;
    }
}

#[async_trait]
impl VertexStoreAccess for FakeStore {
    async fn managed_store(
        &self,
        vector_store_id: &str,
    ) -> Result<Option<ManagedVectorStore>, StoreAccessError> {
        self.events.push(format!("store:{vector_store_id}"));
        let state = self.state.lock().unwrap();
        if state.lookup_fails {
            return Err(StoreAccessError {
                status: 500,
                detail: "Unable to validate vector store access".to_owned(),
            });
        }
        Ok(state.store.clone())
    }

    async fn assert_access(
        &self,
        store: &ManagedVectorStore,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), StoreAccessError> {
        self.events.push(format!(
            "access:{}",
            store.0.vector_store_id.clone().unwrap_or_default()
        ));
        self.events
            .push(format!("access-key:{}", fingerprint(auth)));
        if self.state.lock().unwrap().denies {
            return Err(StoreAccessError {
                status: 403,
                detail: "Access denied: You do not have permission to access this vector store"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

pub(crate) struct FakeCredentials {
    events: Events,
}

#[async_trait]
impl VertexCredentialLookup for FakeCredentials {
    async fn credentials(
        &self,
        project: Option<&str>,
        location: Option<&str>,
    ) -> Option<VertexPassThroughCredentials> {
        self.events.push(format!(
            "credentials:{}:{}",
            project.unwrap_or("None"),
            location.unwrap_or("None")
        ));
        None
    }
}

pub(crate) struct FakeLookup {
    events: Events,
    deployment: Mutex<Option<Deployment>>,
}

impl FakeLookup {
    pub(crate) fn returns(&self, deployment: Deployment) {
        self.deployment.lock().unwrap().replace(deployment);
    }
}

impl VertexDeploymentLookup for FakeLookup {
    fn deployment_for_pass_through(&self, model: &str) -> Result<Option<Deployment>, LookupError> {
        self.events.push(format!("lookup:{model}"));
        let deployment = self
            .deployment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(deployment)
    }
}

#[derive(Clone)]
pub(crate) struct SeenRelay {
    pub(crate) endpoint: String,
    pub(crate) target: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) is_streaming: bool,
    pub(crate) body: String,
    pub(crate) model_info: Option<String>,
    pub(crate) auth: String,
}

impl SeenRelay {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _value)| header == name)
            .map(|(_header, value)| value.as_str())
    }
}

pub(crate) struct FakeRelay {
    events: Events,
    failure: Mutex<Option<RelayError>>,
    seen: Mutex<Vec<SeenRelay>>,
}

impl FakeRelay {
    pub(crate) fn fail(&self, error: RelayError) {
        self.failure.lock().unwrap().replace(error);
    }

    pub(crate) fn seen(&self) -> Vec<SeenRelay> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl VertexRelay for FakeRelay {
    async fn relay(&self, call: VertexRelayCall<'_>) -> Result<Response, RelayError> {
        self.events.push(format!("relay:{}", call.endpoint));
        let mut headers: Vec<(String, String)> = call
            .custom_headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
            .collect();
        headers.sort();
        let model_info = call
            .request
            .extensions()
            .get::<PassThroughState>()
            .and_then(|state| state.deployment_model_info.as_ref())
            .map(|info| serde_json::to_string(info).unwrap());
        let seen = SeenRelay {
            endpoint: call.endpoint.to_owned(),
            target: call.target.to_owned(),
            headers,
            is_streaming: call.is_streaming,
            body: String::new(),
            model_info,
            auth: fingerprint(call.auth),
        };
        let bytes = to_bytes(mem::take(call.request.body_mut()), usize::MAX)
            .await
            .unwrap();
        self.seen.lock().unwrap().push(SeenRelay {
            body: String::from_utf8(bytes.to_vec()).unwrap(),
            ..seen
        });
        let failure = self.failure.lock().unwrap().take();
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(Response::builder()
            .status(200)
            .header("x-relayed", "yes")
            .body(Body::from("relayed"))
            .unwrap())
    }
}

// the router credentials path loads a token, as the production executor loads the proxy's ADC
struct FakeExecutor;

impl CredentialExecutor for FakeExecutor {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        let owned_project = project.map(str::to_owned);
        Box::pin(async move {
            let snapshot = CredentialSnapshot {
                token: Some(SecretString::from("tok-upstream")),
                state: Some(TokenState::Fresh),
                expires_at: None,
                expired: None,
                valid: None,
                quota_project_id: None,
                project_id: owned_project.clone(),
            };
            Ok(LoadedCredential {
                credential: Some(Arc::new(snapshot)),
                project: owned_project,
            })
        })
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> Pin<
        Box<dyn Future<Output = Result<CredentialSnapshot, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(async { Err(CredentialCacheError::MissingToken) })
    }
}

pub(crate) struct Fakes {
    pub(crate) events: Events,
    pub(crate) key: Arc<FakeKeyAuth>,
    pub(crate) store: Arc<FakeStore>,
    pub(crate) credentials: Arc<FakeCredentials>,
    pub(crate) lookup: Arc<FakeLookup>,
    pub(crate) relay: Arc<FakeRelay>,
    pub(crate) model_cost: Arc<CatalogStore>,
}

impl Fakes {
    pub(crate) fn new() -> Self {
        let events = Events::default();
        Self {
            key: Arc::new(FakeKeyAuth {
                events: events.clone(),
                rejection: Mutex::new(None),
            }),
            store: Arc::new(FakeStore {
                events: events.clone(),
                state: Mutex::new(StoreState::default()),
            }),
            credentials: Arc::new(FakeCredentials {
                events: events.clone(),
            }),
            lookup: Arc::new(FakeLookup {
                events: events.clone(),
                deployment: Mutex::new(None),
            }),
            relay: Arc::new(FakeRelay {
                events: events.clone(),
                failure: Mutex::new(None),
                seen: Mutex::new(Vec::new()),
            }),
            model_cost: Arc::default(),
            events,
        }
    }

    pub(crate) fn deps(&self) -> VertexRouteDeps {
        self.build(true)
    }

    pub(crate) fn deps_without_lookup(&self) -> VertexRouteDeps {
        self.build(false)
    }

    fn build(&self, with_lookup: bool) -> VertexRouteDeps {
        let key: Arc<FakeKeyAuth> = Arc::clone(&self.key);
        let store: Arc<FakeStore> = Arc::clone(&self.store);
        let credential_lookup: Arc<FakeCredentials> = Arc::clone(&self.credentials);
        let relay_port: Arc<FakeRelay> = Arc::clone(&self.relay);
        let lookup: Arc<FakeLookup> = Arc::clone(&self.lookup);
        let deployment_port: Arc<dyn VertexDeploymentLookup> = lookup;
        let deployment_lookup = with_lookup.then_some(deployment_port);
        VertexRouteDeps {
            key_auth: key,
            store_access: store,
            credentials: credential_lookup,
            deployment_lookup,
            relay: relay_port,
            resolution: VertexResolution {
                model_cost: Arc::clone(&self.model_cost),
                known_model_names: BTreeSet::new(),
                custom_providers: BTreeSet::new(),
                environment: BTreeMap::new(),
                registry: JSONProviderRegistry::default(),
                policies: ProviderPolicies::default(),
                globals: GlobalCredentials::default(),
            },
            auth: VertexAuthParts {
                clock: Arc::new(SystemClock),
                executor: Arc::new(FakeExecutor),
                tasks: TaskTracker::new(),
                master_key: None,
                auth_mode: AuthModeFlags::default(),
                custom_auth_configured: false,
                litellm_key_header_name: None,
                endpoint_headers: Vec::new(),
            },
        }
    }
}

pub(crate) fn request(method: &str, uri: &str) -> Request {
    request_with_body(method, uri, "{}")
}

pub(crate) fn request_with_body(method: &str, uri: &str, body: &str) -> Request {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-goog-api-key", VERTEX_CREDENTIAL)
        .body(Body::from(body.to_owned()))
        .unwrap()
}

pub(crate) fn request_without_credential(method: &str, uri: &str) -> Request {
    let mut request = request_with_body(method, uri, "{}");
    request.headers_mut().remove("x-goog-api-key");
    request
}

pub(crate) fn with_header(mut request: Request, name: &str, value: &str) -> Request {
    request.headers_mut().insert(
        HeaderName::from_bytes(name.as_bytes()).unwrap(),
        HeaderValue::from_str(value).unwrap(),
    );
    request
}

pub(crate) fn with_headers(mut request: Request, headers: &[(&str, &str)]) -> Request {
    for (name, value) in headers {
        request = with_header(request, name, value);
    }
    request
}

pub(crate) fn with_caller(mut request: Request) -> Request {
    request.extensions_mut().insert(master_caller());
    request
}

pub(crate) async fn call(deps: VertexRouteDeps, request: Request) -> Response {
    vertex_routes_router(deps).oneshot(request).await.unwrap()
}

pub(crate) async fn call_authed(fakes: &Fakes, request: Request) -> Response {
    call(fakes.deps(), with_caller(request)).await
}

pub(crate) async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[derive(serde::Deserialize)]
pub(crate) struct ErrorEnvelope {
    pub(crate) error: ErrorFields,
}

#[derive(serde::Deserialize)]
pub(crate) struct ErrorFields {
    pub(crate) message: String,
    #[serde(rename = "type")]
    pub(crate) error_type: String,
    pub(crate) param: Option<String>,
    pub(crate) code: Option<String>,
}

#[derive(serde::Deserialize)]
pub(crate) struct DetailEnvelope {
    pub(crate) detail: String,
}

pub(crate) fn error_envelope(text: &str) -> ErrorEnvelope {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn detail_envelope(text: &str) -> DetailEnvelope {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn vector_store(id: &str, litellm_params: &str) -> ManagedVectorStore {
    let text = format!(r#"{{"vector_store_id":"{id}","litellm_params":{litellm_params}}}"#);
    serde_json::from_str(&text).unwrap()
}

pub(crate) fn parameters(pairs: &[(&str, Json)]) -> JsonObject {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

pub(crate) fn json_text(text: &str) -> Json {
    Json::Text(text.to_owned())
}
