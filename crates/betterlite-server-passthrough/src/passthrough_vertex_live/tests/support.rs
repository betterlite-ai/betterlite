use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_vertex::credential_sources::sdk::{CredentialClock, SystemClock};
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use betterlite_vertex::token_refresh::CredentialRefresh;
use tokio_util::task::TaskTracker;

use crate::pass_through_credentials::{
    DeploymentParameters, PassThroughDeployment, PassthroughEndpointRouter, ProviderResolver,
    VertexPassThroughCredentials,
};
use crate::passthrough::websocket::WebSocketState;
use crate::passthrough_openai_routes::socket::{WebSocketArgs, WebSocketRelayPort};
use crate::passthrough_openai_routes::testing::ScriptedSocket;
use crate::passthrough_openai_routes::tests::testing::{RecordingRelay, credentials};
use crate::passthrough_vertex_live::{
    LIVE_ENDPOINT, LiveFailurePort, LiveModelPort, VertexLiveArgs, VertexLiveDeps,
};
use crate::vertex_passthrough_auth::tests::support::{FakeExecutor, LoadResult, loaded};

pub(super) const TOKEN: &str = "ya29.live-secret-token";
pub(super) const BIDI: &str = "/ws/google.cloud.aiplatform.v1.LlmBidiService/BidiGenerateContent";

pub(super) struct StaticModels {
    pub(super) deployments: Vec<DeploymentSpec>,
    pub(super) reads: AtomicUsize,
}

impl LiveModelPort for StaticModels {
    fn model_list(&self) -> Vec<DeploymentSpec> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.deployments.clone()
    }
}

#[derive(Default)]
pub(super) struct RecordingFailures {
    pub(super) texts: Mutex<Vec<String>>,
}

impl RecordingFailures {
    pub(super) fn texts(&self) -> Vec<String> {
        self.texts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl LiveFailurePort for RecordingFailures {
    async fn post_call_failure(&self, _auth: &UserAPIKeyAuth, error_text: &str) {
        self.texts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(error_text.to_owned());
    }
}

pub(super) struct Harness {
    pub(super) deps: Arc<VertexLiveDeps>,
    pub(super) relay: Arc<RecordingRelay>,
    pub(super) failures: Arc<RecordingFailures>,
    pub(super) executor: Arc<FakeExecutor>,
}

pub(super) struct Setup {
    pub(super) router: PassthroughEndpointRouter,
    pub(super) loads: Vec<LoadResult>,
    pub(super) models: Option<Arc<dyn LiveModelPort>>,
    pub(super) catalog: Arc<ModelCatalog>,
}

pub(super) fn setup(environment: &[(&str, &str)]) -> Setup {
    Setup {
        router: credentials(environment),
        loads: vec![Ok(loaded(TOKEN, Some("token-project")))],
        models: None,
        catalog: Arc::new(ModelCatalog::default()),
    }
}

pub(super) fn bundled() -> Arc<ModelCatalog> {
    BundledCatalog::default().get()
}

pub(super) fn harness(setup: Setup) -> Harness {
    let executor = Arc::new(FakeExecutor::scripted(setup.loads));
    let executor_handle = Arc::clone(&executor);
    let executor_port: Arc<dyn CredentialExecutor> = executor_handle;
    let clock: Arc<dyn CredentialClock> = Arc::new(SystemClock);
    let cache = Arc::new(CredentialCache::new(clock, executor_port));
    let relay = Arc::new(RecordingRelay::new());
    let relay_handle = Arc::clone(&relay);
    let relay_port: Arc<dyn WebSocketRelayPort> = relay_handle;
    let failures = Arc::new(RecordingFailures::default());
    let failures_handle = Arc::clone(&failures);
    let failure_port: Arc<dyn LiveFailurePort> = failures_handle;
    let deps = VertexLiveDeps {
        credentials: Arc::new(RwLock::new(setup.router)),
        tokens: CredentialRefresh::new(cache, TaskTracker::new()),
        catalog: setup.catalog,
        relay: relay_port,
        models: setup.models,
        failures: failure_port,
    };
    Harness {
        deps: Arc::new(deps),
        relay,
        failures,
        executor,
    }
}

pub(super) fn args(
    model: Option<&str>,
    vertex_project: Option<&str>,
    vertex_location: Option<&str>,
) -> VertexLiveArgs {
    VertexLiveArgs {
        model: model.map(str::to_owned),
        vertex_project: vertex_project.map(str::to_owned),
        vertex_location: vertex_location.map(str::to_owned),
    }
}

pub(super) fn record(
    project: Option<&str>,
    location: Option<&str>,
    credentials: Option<Json>,
) -> VertexPassThroughCredentials {
    VertexPassThroughCredentials {
        vertex_project: project.map(str::to_owned),
        vertex_location: location.map(str::to_owned),
        vertex_credentials: credentials,
    }
}

pub(super) fn socket(headers: &[(&str, &str)], client_state: WebSocketState) -> ScriptedSocket {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).expect("the header name is valid"),
            HeaderValue::from_bytes(value.as_bytes()).expect("the header value is valid"),
        );
    }
    ScriptedSocket {
        events: Mutex::new(Vec::new()),
        headers: map,
        path: LIVE_ENDPOINT.to_owned(),
        query: String::new(),
        client_state,
    }
}

pub(super) fn connected() -> ScriptedSocket {
    socket(&[], WebSocketState::Connected)
}

pub(super) fn deployment(model_name: &str, model: Option<&str>) -> DeploymentSpec {
    let mut litellm_params = JsonObject::new();
    if let Some(upstream) = model {
        litellm_params.insert("model".to_owned(), Json::Text(upstream.to_owned()));
    }
    DeploymentSpec {
        model_name: model_name.to_owned(),
        litellm_params,
        model_info: JsonObject::new(),
        extra: JsonObject::new(),
    }
}

pub(super) fn models(deployments: Vec<DeploymentSpec>) -> Arc<StaticModels> {
    Arc::new(StaticModels {
        deployments,
        reads: AtomicUsize::new(0),
    })
}

// get_llm_provider for the test models: a known provider prefix names the provider, anything else is unknown
pub(super) fn prefix_providers() -> ProviderResolver {
    Arc::new(|model: &str, _custom_llm_provider: Option<&str>| {
        let (provider, _rest) = model.split_once('/')?;
        ["vertex_ai", "gemini"]
            .contains(&provider)
            .then(|| provider.to_owned())
    })
}

pub(super) fn vertex_deployment(
    model_name: &str,
    project: &str,
    location: &str,
) -> PassThroughDeployment {
    PassThroughDeployment {
        model_name: model_name.to_owned(),
        litellm_params: DeploymentParameters {
            model: Some(format!("vertex_ai/{model_name}")),
            custom_llm_provider: None,
            use_in_pass_through: true,
            litellm_credential_name: None,
            api_key: None,
            api_base: None,
            vertex_project: Some(project.to_owned()),
            vertex_location: Some(location.to_owned()),
            vertex_credentials: None,
        },
    }
}

pub(super) fn only_call(relay: &RecordingRelay) -> WebSocketArgs {
    let mut calls = relay.calls();
    assert_eq!(calls.len(), 1);
    calls.remove(0)
}
