use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::credentials::CredentialItem;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::pass_through_credentials::{
    DeploymentParameters, PassThroughDeployment, PassthroughEndpointRouter,
};
use crate::passthrough_common_routes::ports::{
    CallerHeaderSettings, KeyAuthPort, ProviderTargetUrl, QueryRouteParams, QueryRoutePort,
    RequestStreaming, TargetUrlError,
};
use crate::passthrough_common_routes::router::{
    CommonRoutesDeps, common_routes_router, gemini_router,
};
use crate::passthrough_openai_routes::ports::{PassThroughRoutePort, RouteCall, RouteParams};
use crate::passthrough_openai_routes::tests::testing::{credentials, user_key};

pub(crate) const ENVIRONMENT: [(&str, &str); 8] = [
    ("GEMINI_API_KEY", "gemini-upstream"),
    ("COHERE_API_KEY", "cohere-upstream"),
    ("MISTRAL_API_KEY", "mistral-upstream"),
    ("TYPESAFE_API_KEY", "typesafe-upstream"),
    ("OPENROUTER_API_KEY", "openrouter-upstream"),
    ("ANTHROPIC_API_KEY", "anthropic-upstream"),
    ("CURSOR_API_KEY", "cursor-upstream"),
    ("OPENAI_API_KEY", "openai-upstream"),
];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn recorded_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().map_or_else(|_| String::new(), str::to_owned),
            )
        })
        .collect()
}

#[derive(Clone)]
pub(crate) struct RecordedCall {
    pub(crate) endpoint: String,
    pub(crate) target: String,
    pub(crate) streaming: bool,
    pub(crate) provider: Option<String>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) query: Option<IndexMap<String, String>>,
    pub(crate) request_uri: String,
}

pub(crate) struct RecordingHandler {
    calls: Mutex<Vec<RecordedCall>>,
}

impl RecordingHandler {
    pub(crate) fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn calls(&self) -> Vec<RecordedCall> {
        lock(&self.calls).clone()
    }

    fn record(&self, call: RecordedCall) {
        lock(&self.calls).push(call);
    }
}

impl Default for RecordingHandler {
    fn default() -> Self {
        Self::new()
    }
}

fn recorded(params: RouteParams, request: &Request) -> RecordedCall {
    RecordedCall {
        endpoint: params.endpoint,
        target: params.target,
        streaming: params.is_streaming_request,
        provider: params.custom_llm_provider,
        headers: recorded_headers(&params.custom_headers),
        query: None,
        request_uri: request.uri().to_string(),
    }
}

#[async_trait]
impl PassThroughRoutePort for RecordingHandler {
    async fn call_route(&self, params: RouteParams, call: RouteCall<'_>) -> Response {
        self.record(recorded(params, call.request));
        (StatusCode::CREATED, "relayed").into_response()
    }
}

#[async_trait]
impl QueryRoutePort for RecordingHandler {
    async fn call_route(&self, params: QueryRouteParams, call: RouteCall<'_>) -> Response {
        let recorded_call = RecordedCall {
            query: params.query_params,
            ..recorded(params.route, call.request)
        };
        self.record(recorded_call);
        (StatusCode::CREATED, "relayed").into_response()
    }
}

pub(crate) struct FakeKeyAuth {
    seen: Mutex<Vec<String>>,
    failure: Option<StatusCode>,
}

impl FakeKeyAuth {
    pub(crate) fn accepting() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            failure: None,
        }
    }

    pub(crate) fn rejecting(status: StatusCode) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            failure: Some(status),
        }
    }

    pub(crate) fn seen(&self) -> Vec<String> {
        lock(&self.seen).clone()
    }
}

#[async_trait]
impl KeyAuthPort for FakeKeyAuth {
    async fn authenticate(
        &self,
        api_key: &SecretString,
        _request: &mut Request,
    ) -> Result<UserAPIKeyAuth, Response> {
        lock(&self.seen).push(api_key.expose_secret().to_owned());
        if let Some(status) = self.failure {
            return Err((status, "denied").into_response());
        }
        Ok(user_key().expect("the test key builds"))
    }
}

pub(crate) struct FakeTargetUrl {
    seen: Mutex<Vec<(String, String)>>,
    failing: bool,
}

impl FakeTargetUrl {
    pub(crate) fn accepting() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            failing: false,
        }
    }

    pub(crate) fn failing() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            failing: true,
        }
    }

    pub(crate) fn seen(&self) -> Vec<(String, String)> {
        lock(&self.seen).clone()
    }
}

impl ProviderTargetUrl for FakeTargetUrl {
    fn target_url(&self, base: &str, endpoint: &str) -> Result<String, TargetUrlError> {
        lock(&self.seen).push((base.to_owned(), endpoint.to_owned()));
        if self.failing {
            return Err(TargetUrlError::InvalidBase {
                base: base.to_owned(),
            });
        }
        Ok(format!("{}/{endpoint}", base.trim_end_matches('/')))
    }
}

pub(crate) struct FakeStreaming {
    streaming: bool,
    failing: bool,
}

impl FakeStreaming {
    pub(crate) fn new(streaming: bool) -> Self {
        Self {
            streaming,
            failing: false,
        }
    }

    pub(crate) fn failing() -> Self {
        Self {
            streaming: false,
            failing: true,
        }
    }
}

#[async_trait]
impl RequestStreaming for FakeStreaming {
    async fn is_streaming(&self, _request: &mut Request) -> Result<bool, Response> {
        if self.failing {
            return Err((StatusCode::BAD_REQUEST, "unreadable body").into_response());
        }
        Ok(self.streaming)
    }
}

pub(crate) struct DepsParts {
    pub(crate) handler: Arc<RecordingHandler>,
    pub(crate) targets: Arc<FakeTargetUrl>,
    pub(crate) auth: Arc<FakeKeyAuth>,
    pub(crate) streaming: Arc<FakeStreaming>,
    pub(crate) caller_headers: CallerHeaderSettings,
}

pub(crate) fn default_parts() -> DepsParts {
    DepsParts {
        handler: Arc::new(RecordingHandler::new()),
        targets: Arc::new(FakeTargetUrl::accepting()),
        auth: Arc::new(FakeKeyAuth::accepting()),
        streaming: Arc::new(FakeStreaming::new(false)),
        caller_headers: CallerHeaderSettings::default(),
    }
}

pub(crate) struct Harness {
    pub(crate) deps: Arc<CommonRoutesDeps>,
    pub(crate) parts: DepsParts,
}

impl Harness {
    pub(crate) fn router(&self) -> Router {
        common_routes_router(Arc::clone(&self.deps))
    }

    pub(crate) fn gemini(&self) -> Router {
        gemini_router(Arc::clone(&self.deps))
    }
}

pub(crate) fn harness(environment: &[(&str, &str)]) -> Harness {
    harness_with(environment, default_parts(), Vec::new())
}

pub(crate) fn harness_with(
    environment: &[(&str, &str)],
    parts: DepsParts,
    cursor_credentials: Vec<CredentialItem>,
) -> Harness {
    harness_with_credentials(credentials(environment), parts, cursor_credentials)
}

pub(crate) fn harness_with_credentials(
    credentials_router: PassthroughEndpointRouter,
    parts: DepsParts,
    cursor_credentials: Vec<CredentialItem>,
) -> Harness {
    let handler: Arc<dyn PassThroughRoutePort> = Arc::<RecordingHandler>::clone(&parts.handler);
    let gemini_handler: Arc<dyn QueryRoutePort> = Arc::<RecordingHandler>::clone(&parts.handler);
    let key_auth: Arc<dyn KeyAuthPort> = Arc::<FakeKeyAuth>::clone(&parts.auth);
    let target_url: Arc<dyn ProviderTargetUrl> = Arc::<FakeTargetUrl>::clone(&parts.targets);
    let streaming: Arc<dyn RequestStreaming> = Arc::<FakeStreaming>::clone(&parts.streaming);
    let deps = Arc::new(CommonRoutesDeps {
        handler,
        gemini_handler,
        key_auth,
        target_url,
        streaming,
        credentials: Arc::new(SharedEndpointRouter::from(credentials_router)),
        cursor_credentials,
        caller_headers: parts.caller_headers.clone(),
    });
    Harness { deps, parts }
}

// a pass-through deployment that supplies its own key, which may be empty
pub(crate) fn credentials_with_deployment(
    environment: &[(&str, &str)],
    provider: &'static str,
    api_key: Option<&str>,
) -> PassthroughEndpointRouter {
    let mut router = credentials(environment);
    let resolved = provider.to_owned();
    router.resolve_provider =
        Arc::new(move |_model: &str, _provider: Option<&str>| Some(resolved.clone()));
    router.deployments = vec![PassThroughDeployment {
        model_name: "test-deployment".to_owned(),
        litellm_params: DeploymentParameters {
            model: Some(format!("{provider}/model")),
            custom_llm_provider: Some(provider.to_owned()),
            use_in_pass_through: true,
            litellm_credential_name: None,
            api_key: api_key.map(SecretString::from),
            api_base: None,
            vertex_project: None,
            vertex_location: None,
            vertex_credentials: None,
        },
    }];
    router
}
