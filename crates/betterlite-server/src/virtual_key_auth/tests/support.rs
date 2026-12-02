use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, Uri};
use betterlite_auth::agent_policy::caller::AgentCaller;
use betterlite_auth::auth_admission::input::{CentralChecksGate, CommonChecksRun};
use betterlite_auth::auth_admission::ports::ManagedAdmission;
use betterlite_auth::auth_admission::principal::PrincipalRequest;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::auth_errors::request_state::{ReceivedClock, RequestTelemetry};
use betterlite_auth::auth_request_models::catalog::CatalogError;
use betterlite_auth::auth_route_patterns::canonical::{
    RequestRouteSource, ScopeError, ScopeFields, get_request_route,
};
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::central_auth_checks::input::EndUserIdResolution;
use betterlite_auth::key_context::model_access::ModelNameRules;
use betterlite_auth::managed_admission::error::AdmissionError;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::{AuthInput, ParentOtelSpan, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use super::websocket::{self, SocketAnswer, SocketRequest};
use super::{Denied, Received, Source, authorize, builder, internal_job};
use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::failures::stage_failure_response;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::auth_errors::AuthFailureHook;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TokenView {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub user_role: Option<String>,
    #[serde(default)]
    pub request_route: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WireError {
    pub error: WireBody,
}

#[derive(Debug, Deserialize)]
pub struct WireBody {
    pub message: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub param: Option<String>,
    pub code: String,
}

pub struct FixedClock(pub DateTime<Utc>);

impl ReceivedClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

#[derive(Default)]
pub struct RecordingTelemetry {
    pub started: AtomicUsize,
    pub paths: Mutex<Vec<String>>,
}

impl RequestTelemetry for RecordingTelemetry {
    fn start_request_span(
        &self,
        _start: DateTime<Utc>,
        _headers: &BTreeMap<String, String>,
    ) -> ParentOtelSpan {
        self.started.fetch_add(1, Ordering::AcqRel);
        ParentOtelSpan::Opaque
    }

    fn has_route_setter(&self) -> bool {
        true
    }

    fn set_route_attributes(&self, _span: &ParentOtelSpan, url_path: &str, _route: Option<&str>) {
        self.paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(url_path.to_owned());
    }
}

pub struct FakeResolver {
    pub token: Option<UserAPIKeyAuth>,
    pub failure: Option<AuthFailure>,
    pub calls: AtomicUsize,
}

impl FakeResolver {
    pub fn token(token: UserAPIKeyAuth) -> Self {
        Self {
            token: Some(token),
            failure: None,
            calls: AtomicUsize::new(0),
        }
    }

    pub fn invalid() -> Self {
        Self::failed(AuthFailure::Http {
            detail: "invalid virtual key".to_owned(),
            param: None,
            status_code: 401,
            invalid_virtual_key: true,
        })
    }

    pub fn missing() -> Self {
        Self::failed(AuthFailure::Other {
            message: "not in the database".to_owned(),
            param: None,
        })
    }

    fn failed(failure: AuthFailure) -> Self {
        Self {
            token: None,
            failure: Some(failure),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl MasterKeyResolver for FakeResolver {
    async fn resolve(&self, looked_up: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        match (&self.token, &self.failure) {
            (Some(token), _) => Ok(token.clone()),
            (None, Some(failure)) => Err(failure.clone()),
            (None, None) => Err(AuthFailure::Other {
                message: format!("{looked_up} is unknown"),
                param: None,
            }),
        }
    }
}

// the oracle's database is empty, so the lookup reports the invalid-token 401 LiteLLM's store raises
struct UnknownKey;

#[async_trait]
impl MasterKeyResolver for UnknownKey {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Err(AuthFailure::Http {
            detail: "Authentication Error, Invalid proxy server token passed.".to_owned(),
            param: None,
            status_code: 401,
            invalid_virtual_key: false,
        })
    }
}

pub struct CustomAnswer {
    pub answer: JsonData,
    pub calls: AtomicUsize,
}

impl CustomAnswer {
    pub fn new(answer: JsonData) -> Self {
        Self {
            answer,
            calls: AtomicUsize::new(0),
        }
    }

    pub fn fields(entries: Vec<(&str, JsonData)>) -> Self {
        Self::new(object(entries))
    }
}

#[async_trait]
impl super::ports::CustomAuth for CustomAnswer {
    async fn authenticate(
        &self,
        _request: super::ports::CustomRequest<'_>,
    ) -> Result<JsonData, AuthFailure> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(self.answer.clone())
    }
}

pub struct CustomFailure(pub AuthFailure);

#[async_trait]
impl super::ports::CustomAuth for CustomFailure {
    async fn authenticate(
        &self,
        _request: super::ports::CustomRequest<'_>,
    ) -> Result<JsonData, AuthFailure> {
        Err(self.0.clone())
    }
}

pub struct CustomEcho {
    pub agent: Option<String>,
}

#[async_trait]
impl super::ports::CustomAuth for CustomEcho {
    async fn authenticate(
        &self,
        request: super::ports::CustomRequest<'_>,
    ) -> Result<JsonData, AuthFailure> {
        use secrecy::ExposeSecret as _;
        let key = request
            .api_key
            .map(|secret| secret.expose_secret().to_owned())
            .unwrap_or_default();
        let mut entries = vec![
            ("user_id", JsonData::String(key.clone())),
            ("api_key", JsonData::String(key)),
        ];
        if let Some(agent) = &self.agent {
            entries.push(("agent_id", JsonData::String(agent.clone())));
        }
        Ok(object(entries))
    }
}

pub struct PostCheck {
    pub mark: Option<String>,
    pub calls: AtomicUsize,
}

impl PostCheck {
    pub fn new(mark: Option<&str>) -> Self {
        Self {
            mark: mark.map(str::to_owned),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl super::ports::PostCustomAuth for PostCheck {
    async fn check(
        &self,
        auth: UserAPIKeyAuth,
        _request: super::ports::CustomRequest<'_>,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(match &self.mark {
            Some(mark) => with_user_id(&auth, mark),
            None => auth,
        })
    }
}

pub struct FailingPrincipal {
    pub calls: AtomicUsize,
}

impl FailingPrincipal {
    pub fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }
}

impl Default for FailingPrincipal {
    fn default() -> Self {
        Self::new()
    }
}

impl super::ports::PrincipalProjection for FailingPrincipal {
    fn project(
        &self,
        _request: &PrincipalRequest<'_>,
        _auth: &UserAPIKeyAuth,
    ) -> Result<AuthContext, super::ports::ProjectionError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Err(super::ports::ProjectionError)
    }
}

pub struct RecordingSeal {
    pub order: Arc<Mutex<Vec<&'static str>>>,
}

impl super::ports::IdentitySeal for RecordingSeal {
    fn seal(&self, _auth: &UserAPIKeyAuth, _model: Option<&str>) {
        self.order
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("seal");
    }
}

pub struct RecordingScopes {
    pub order: Arc<Mutex<Vec<&'static str>>>,
}

struct ScopeGuard(Arc<Mutex<Vec<&'static str>>>);

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("close");
    }
}

impl super::ports::AuthScopes for RecordingScopes {
    fn enter(&self) -> Box<dyn Send + '_> {
        self.order
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("enter");
        Box::new(ScopeGuard(Arc::clone(&self.order)))
    }
}

pub struct RecoveringAdmission {
    pub token: UserAPIKeyAuth,
    pub calls: AtomicUsize,
}

impl RecoveringAdmission {
    pub fn new(token: UserAPIKeyAuth) -> Self {
        Self {
            token,
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl super::ports::InternalAdmission for RecoveringAdmission {
    async fn admit(
        &self,
        _auth: &UserAPIKeyAuth,
        _route: &str,
        _request_data: &JsonObject,
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(Some(self.token.clone()))
    }
}

#[derive(Debug, Default)]
pub struct SeenIdentity {
    pub user_id: Option<String>,
    pub request_route: Option<String>,
    pub custom: bool,
    pub has_reservation: bool,
    pub error_type: String,
}

#[derive(Default)]
pub struct RecordingHook {
    pub seen: Mutex<Vec<SeenIdentity>>,
}

#[async_trait]
impl AuthFailureHook for RecordingHook {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        let mut token = call.identity.clone();
        let fields =
            betterlite_auth::auth_key_validation::request_identity::request_identity(&mut token);
        let identity = SeenIdentity {
            user_id: token_view(call.identity).user_id,
            request_route: fields.route.clone(),
            custom: *fields.custom,
            has_reservation: fields.reservation.is_some(),
            error_type: format!("{:?}", call.error_type),
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(identity);
        Ok(None)
    }
}

pub struct Names;
pub struct Managed;
pub struct EndUsers;
pub struct Gate {
    pub failure: Option<ProxyException>,
    pub runs: AtomicUsize,
}

impl Gate {
    pub fn failing(failure: ProxyException) -> Self {
        Self {
            failure: Some(failure),
            runs: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ModelNameRules for Names {
    async fn normalize(&self, _request_data: &mut JsonObject) -> Result<(), CatalogError> {
        Ok(())
    }

    async fn resolve_alias(&self, _request_data: &mut JsonObject) -> Result<(), CatalogError> {
        Ok(())
    }
}

#[async_trait]
impl ManagedAdmission for Managed {
    async fn admit(&self, _auth: &mut UserAPIKeyAuth) -> Result<(), AdmissionError> {
        Ok(())
    }

    async fn prepare(
        &self,
        _auth: &mut UserAPIKeyAuth,
        _target_name: &str,
        _billable: bool,
    ) -> Result<(), AdmissionError> {
        Ok(())
    }
}

#[async_trait]
impl EndUserIdResolution for EndUsers {
    fn raw_id(&self, _body: &JsonObject, _headers: &HeaderMap) -> Option<String> {
        None
    }

    async fn resolve(
        &self,
        _raw: Option<&str>,
        _key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<String>, CentralChecksError> {
        Ok(None)
    }
}

#[async_trait]
impl CentralChecksGate for Gate {
    async fn run(&self, _request: CommonChecksRun<'_>) -> Result<(), CentralChecksError> {
        self.runs.fetch_add(1, Ordering::AcqRel);
        match &self.failure {
            Some(failure) => Err(CentralChecksError::Proxy(Box::new(failure.clone()))),
            None => Ok(()),
        }
    }
}

fn resolve_model(
    _body: Option<&str>,
    _cli: Option<&str>,
    _endpoint: Option<&str>,
    _kind: betterlite_auth::agent_policy::inference::InferenceModelKind,
) -> Option<String> {
    None
}

pub fn admission_rule(state: Arc<ServerState>, gate: Arc<Gate>) -> Arc<AuthAdmissionRule> {
    let names: Arc<dyn ModelNameRules> = Arc::new(Names);
    let end_users: Arc<dyn EndUserIdResolution> = Arc::new(EndUsers);
    Arc::new(AuthAdmissionRule {
        auth: token(&[("user_id", JsonData::String("master".to_owned()))]),
        api_key: SecretString::from("sk-test".to_owned()),
        force_virtual_key_checks: false,
        path_model: None,
        path_model_name: None,
        cli_model: None,
        registry: Arc::new(PassThroughRegistry {
            root_path: String::new(),
            registrations: Vec::new(),
        }),
        names,
        resolve_model: Arc::new(resolve_model),
        managed: Arc::new(Managed),
        checks: gate,
        end_users,
        state,
        applied: Mutex::new(None),
        recovered: AtomicBool::new(false),
    })
}

pub fn no_db_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: "No DB Connected".to_owned(),
        error_type: "no_db_connection".to_owned(),
        param: None,
        code: ExceptionCode::Status(400),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("the test config loads")
}

pub fn state(config: &Config) -> Arc<ServerState> {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1))
        .expect("the test executor builds");
    let shared = Arc::new(
        shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            BTreeMap::new(),
        )
        .expect("the shared state builds"),
    );
    Arc::new(ServerState::new(config, Arc::new(executor), shared))
}

pub fn state_yaml(source: &str) -> Arc<ServerState> {
    state(&config(source))
}

pub fn object(entries: Vec<(&str, JsonData)>) -> JsonData {
    JsonData::Object(
        entries
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

pub fn token(entries: &[(&str, JsonData)]) -> UserAPIKeyAuth {
    let JsonData::Object(fields) = object(entries.to_vec()) else {
        panic!("the fields are an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the token constructs")
}

pub fn with_user_id(token: &UserAPIKeyAuth, user_id: &str) -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> =
        serde_json::from_slice(&serde_json::to_vec(token).expect("the token serializes"))
            .expect("the token fields decode");
    fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the token reconstructs")
}

pub fn token_view(token: &UserAPIKeyAuth) -> TokenView {
    serde_json::from_slice(&serde_json::to_vec(token).expect("the token serializes"))
        .expect("the token view decodes")
}

pub fn caller_of(token: &UserAPIKeyAuth) -> Option<AgentCaller> {
    let mut token = token.clone();
    betterlite_auth::auth_key_validation::request_identity::request_identity(&mut token)
        .caller
        .clone()
}

pub fn route_of(token: &UserAPIKeyAuth) -> Option<String> {
    let mut token = token.clone();
    betterlite_auth::auth_key_validation::request_identity::request_identity(&mut token)
        .route
        .clone()
}

pub fn custom_of(token: &UserAPIKeyAuth) -> bool {
    let mut token = token.clone();
    *betterlite_auth::auth_key_validation::request_identity::request_identity(&mut token).custom
}

pub fn request(method: &str, uri: &str, headers: &[(&str, &str)], body: &str) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder
        .body(Body::from(body.to_owned()))
        .expect("the request builds")
}

pub fn header_map(headers: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("the header name is valid"),
            HeaderValue::from_str(value).expect("the header value is valid"),
        );
    }
    map
}

pub fn master(key: &str) -> Option<SecretString> {
    Some(SecretString::from(key.to_owned()))
}

pub async fn build(
    state: &Arc<ServerState>,
    master_key: Option<&SecretString>,
    request: Request<Body>,
) -> Result<builder::Resolved, StageFailure> {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, usize::MAX)
        .await
        .expect("the test body is readable");
    let mut source = Source {
        parts: &parts,
        bytes: &bytes,
        state,
    };
    let mut parsed = betterlite_auth::auth_errors::request_state::read_body_deferred(&mut source)
        .await
        .expect("the test body is readable");
    let route = get_request_route(&RequestRouteSource {
        scope: scope_of(&parts),
        url_path: parts.uri.path(),
    });
    builder::Builder {
        state,
        route: &route,
        parts: &parts,
        bytes: &bytes,
        body: &mut parsed.body,
        received: &Received::default(),
        master: master_key,
    }
    .run()
    .await
}

fn scope_of(parts: &Parts) -> Result<Option<ScopeFields<'_>>, ScopeError> {
    Ok(parts
        .extensions
        .get::<super::RouteScope>()
        .map(|scope| ScopeFields {
            path: Some(scope.path.as_str()),
            root_path: scope.root_path.as_deref(),
            app_root_path: scope.app_root_path.as_deref(),
        }))
}

pub async fn authorized(
    state: &Arc<ServerState>,
    master_key: Option<SecretString>,
    mut request: Request<Body>,
) -> Result<Request<Body>, Denied> {
    request.extensions_mut().insert(Arc::clone(state));
    authorize(
        Arc::clone(state),
        master_key,
        request,
        stage_failure_response,
    )
    .await
}

pub fn denied_status(denied: &Denied) -> StatusCode {
    denied.response.status()
}

pub async fn failure_error(failure: &StageFailure) -> WireError {
    let response = stage_failure_response(failure);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the error body is readable");
    serde_json::from_slice(&bytes).expect("the error body is JSON")
}

pub fn extension(token: &Request<Body>) -> UserAPIKeyAuth {
    token
        .extensions()
        .get::<UserAPIKeyAuth>()
        .cloned()
        .expect("the request carries the authenticated identity")
}

pub fn received(request: &Request<Body>) -> Received {
    request
        .extensions()
        .get::<Received>()
        .cloned()
        .expect("the request carries the receive stamp")
}

pub fn principal_subject(request: &Request<Body>) -> Option<String> {
    request
        .extensions()
        .get::<AuthContext>()
        .map(|context| context.principal.subject.clone())
}

pub fn job<'request>(
    key_hash: &'request SecretString,
    uri: &'request Uri,
    headers: &'request HeaderMap,
    bytes: &'request [u8],
) -> internal_job::Job<'request> {
    internal_job::Job {
        key_hash,
        request_data: JsonObject::new(),
        uri,
        headers,
        bytes,
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ObserveInput {
    pub mode: String,
    #[serde(default)]
    pub master_key: Option<String>,
    #[serde(default)]
    pub allow_user_auth: bool,
    #[serde(default)]
    pub metrics_required: bool,
    #[serde(default)]
    pub has_database: bool,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Observed {
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close: Option<u16>,
}

pub async fn observe(input: ObserveInput) -> Result<Observed, String> {
    let allow = input.allow_user_auth;
    let metrics = input.metrics_required;
    let source = match &input.master_key {
        Some(key) => format!(
            "general_settings:\n  master_key: {key}\n  allow_user_auth: {allow}\nlitellm_settings:\n  require_auth_for_metrics_endpoint: {metrics}\n"
        ),
        None => format!(
            "general_settings:\n  allow_user_auth: {allow}\nlitellm_settings:\n  require_auth_for_metrics_endpoint: {metrics}\n"
        ),
    };
    let mut state = state_yaml(&source);
    if input.has_database {
        let Some(slot) = Arc::get_mut(&mut state) else {
            return Err("the oracle state is shared".to_owned());
        };
        slot.auth_key_validation.has_database = true;
        // the oracle's database has no rows, so every lookup misses the way LiteLLM's identity store does
        *slot
            .master_database_auth
            .resolver
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(UnknownKey));
    }
    let headers = header_map(
        &input
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect::<Vec<(&str, &str)>>(),
    );
    let master = input.master_key.as_deref().map(SecretString::from);
    if input.mode == "websocket" {
        let socket = SocketRequest {
            headers: &headers,
            query: None,
            scope_path: Some(input.path.as_str()),
            root_path: None,
            app_root_path: None,
            body: realtime_body(input.model.as_deref()),
        };
        return Ok(match websocket::authenticate(state, master, socket).await {
            SocketAnswer::Authenticated(_) => Observed {
                outcome: "allowed".to_owned(),
                status: None,
                close: None,
            },
            SocketAnswer::Denied(denied) => {
                let close = denied.close_code.or(match &denied.exception {
                    websocket::SocketException::WebSocket { code } => Some(*code),
                    websocket::SocketException::Http { .. } => None,
                });
                let status = match &denied.exception {
                    websocket::SocketException::Http { status, .. } => Some(*status),
                    websocket::SocketException::WebSocket { .. } => None,
                };
                Observed {
                    outcome: "denied".to_owned(),
                    status,
                    close,
                }
            }
        });
    }
    let method = if input.method.is_empty() {
        "GET"
    } else {
        input.method.as_str()
    };
    let path = if input.path.is_empty() {
        "/"
    } else {
        input.path.as_str()
    };
    let request = request(
        method,
        path,
        &input
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect::<Vec<(&str, &str)>>(),
        &input.body,
    );
    match authorized(&state, master, request).await {
        Ok(_) => Ok(Observed {
            outcome: "allowed".to_owned(),
            status: None,
            close: None,
        }),
        Err(denied) => Ok(Observed {
            outcome: "denied".to_owned(),
            status: Some(denied.response.status().as_u16()),
            close: None,
        }),
    }
}

fn realtime_body(model: Option<&str>) -> Vec<u8> {
    format!("{{\"model\": \"{}\"}}", model.unwrap_or_default()).into_bytes()
}

#[cfg(test)]
mod oracle_adapter_tests {
    use super::{ObserveInput, observe, realtime_body};

    #[tokio::test]
    async fn oracle_adapter_preserves_http_and_websocket_answers() {
        assert_eq!(realtime_body(Some("gpt-test")), br#"{"model": "gpt-test"}"#);
        assert_eq!(realtime_body(None), br#"{"model": ""}"#);

        let denied = observe(ObserveInput {
            mode: "http".to_owned(),
            master_key: Some("sk-master".to_owned()),
            allow_user_auth: false,
            metrics_required: false,
            has_database: false,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: std::collections::BTreeMap::new(),
            body: r#"{"model":"gpt-test"}"#.to_owned(),
            model: None,
        })
        .await
        .expect("the HTTP scenario runs");
        assert_eq!(denied.outcome, "denied");
        assert_eq!(denied.status, Some(401));

        let allowed = observe(ObserveInput {
            mode: "websocket".to_owned(),
            master_key: Some("sk-master".to_owned()),
            allow_user_auth: false,
            metrics_required: false,
            has_database: false,
            method: String::new(),
            path: "/v1/realtime".to_owned(),
            model: Some("gpt-test".to_owned()),
            headers: std::collections::BTreeMap::from([(
                "authorization".to_owned(),
                "Bearer sk-master".to_owned(),
            )]),
            body: String::new(),
        })
        .await
        .expect("the WebSocket scenario runs");
        assert_eq!(allowed.outcome, "allowed");
        assert_eq!(allowed.close, None);
    }
}
