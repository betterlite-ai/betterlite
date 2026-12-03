use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, Uri};
use betterlite_auth::agent_policy::caller::AgentCaller;
use betterlite_auth::agent_policy::inference::InferenceModelKind;
use betterlite_auth::auth_admission::input::{CentralChecksGate, CommonChecksRun};
use betterlite_auth::auth_admission::ports::ManagedAdmission;
use betterlite_auth::auth_admission::principal::PrincipalRequest;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::auth_errors::request_state::{
    ReceivedClock, RequestTelemetry, read_body_deferred,
};
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::auth_request_models::catalog::CatalogError;
use betterlite_auth::auth_route_patterns::canonical::{RequestRouteSource, get_request_route};
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::central_auth_checks::input::EndUserIdResolution;
use betterlite_auth::key_context::model_access::ModelNameRules;
use betterlite_auth::managed_admission::error::AdmissionError;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::{AuthInput, ParentOtelSpan, UserAPIKeyAuth};
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use serde::Deserialize;

use super::oracle_support;
use super::websocket::{self, SocketAnswer, SocketRequest};
use super::{Denied, Received, Source, authorize, builder, internal_job};
use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::failures::stage_failure_response;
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
    #[must_use]
    pub(super) const fn token(token: UserAPIKeyAuth) -> Self {
        Self {
            token: Some(token),
            failure: None,
            calls: AtomicUsize::new(0),
        }
    }

    #[must_use]
    pub fn invalid() -> Self {
        Self::failed(AuthFailure::Http {
            detail: "invalid virtual key".to_owned(),
            param: None,
            status_code: 401,
            invalid_virtual_key: true,
        })
    }

    #[must_use]
    pub fn missing() -> Self {
        Self::failed(AuthFailure::Other {
            message: "not in the database".to_owned(),
            param: None,
        })
    }

    #[must_use]
    const fn failed(failure: AuthFailure) -> Self {
        Self {
            token: None,
            failure: Some(failure),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl MasterKeyResolver for FakeResolver {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        match (&self.token, &self.failure) {
            (Some(token), _) => Ok(token.clone()),
            (None, Some(failure)) => Err(failure.clone()),
            (None, None) => Err(AuthFailure::Other {
                message: format!("{hashed_token} is unknown"),
                param: None,
            }),
        }
    }
}

pub struct CustomAnswer {
    pub answer: JsonData,
    pub calls: AtomicUsize,
}

impl CustomAnswer {
    #[must_use]
    pub fn new(answer: JsonData) -> Self {
        Self {
            answer,
            calls: AtomicUsize::new(0),
        }
    }

    #[must_use]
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
    #[must_use]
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
    #[must_use]
    pub const fn new() -> Self {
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
    #[must_use]
    pub const fn new(token: UserAPIKeyAuth) -> Self {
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
        let fields = request_identity(&mut token);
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
    #[must_use]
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
        self.failure.as_ref().map_or(Ok(()), |failure| {
            Err(CentralChecksError::Proxy(Box::new(failure.clone())))
        })
    }
}

const fn resolve_model(
    _body: Option<&str>,
    _cli: Option<&str>,
    _endpoint: Option<&str>,
    _kind: InferenceModelKind,
) -> Option<String> {
    None
}

pub(super) fn admission_rule(state: Arc<ServerState>, gate: Arc<Gate>) -> Arc<AuthAdmissionRule> {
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

#[must_use]
pub(super) fn no_db_exception() -> ProxyException {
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

#[must_use]
pub(super) fn config(source: &str) -> Config {
    oracle_support::config(source).unwrap()
}

pub(super) fn state(config: &Config) -> Arc<ServerState> {
    oracle_support::state(config.clone()).unwrap()
}

pub(super) fn state_yaml(source: &str) -> Arc<ServerState> {
    oracle_support::state_yaml(source, false).unwrap()
}

pub(super) fn object(entries: Vec<(&str, JsonData)>) -> JsonData {
    JsonData::Object(
        entries
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

#[must_use]
pub(super) fn token(entries: &[(&str, JsonData)]) -> UserAPIKeyAuth {
    let fields = entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

#[must_use]
pub(super) fn with_user_id(_token: &UserAPIKeyAuth, user_id: &str) -> UserAPIKeyAuth {
    token(&[("user_id", JsonData::String(user_id.to_owned()))])
}

#[must_use]
pub(super) fn token_view(token: &UserAPIKeyAuth) -> TokenView {
    serde_json::from_slice(&serde_json::to_vec(token).unwrap()).unwrap()
}

#[must_use]
pub(super) fn caller_of(token: &UserAPIKeyAuth) -> Option<AgentCaller> {
    let mut token_copy = token.clone();
    request_identity(&mut token_copy).caller.clone()
}

#[must_use]
pub(super) fn route_of(token: &UserAPIKeyAuth) -> Option<String> {
    let mut token_copy = token.clone();
    request_identity(&mut token_copy).route.clone()
}

#[must_use]
pub(super) fn custom_of(token: &UserAPIKeyAuth) -> bool {
    let mut token_copy = token.clone();
    *request_identity(&mut token_copy).custom
}

#[must_use]
pub(super) fn request(
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Request<Body> {
    oracle_support::request(method, uri, headers, body).unwrap()
}

pub(super) fn header_map(headers: &[(&str, &str)]) -> HeaderMap {
    oracle_support::header_map(headers).unwrap()
}

pub(super) fn master(key: &str) -> Option<SecretString> {
    Some(SecretString::from(key.to_owned()))
}

#[must_use]
pub(super) async fn build(
    state: &Arc<ServerState>,
    master_key: Option<&SecretString>,
    request: Request<Body>,
) -> Result<builder::Resolved, StageFailure> {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap();
    let mut source = Source {
        parts: &parts,
        bytes: &bytes,
        state,
    };
    let mut parsed = read_body_deferred(&mut source).await.unwrap();
    let route = get_request_route(&RequestRouteSource {
        scope: Ok(None),
        url_path: parts.uri.path(),
    });
    let builder = builder::Builder {
        state,
        route: &route,
        parts: &parts,
        bytes: &bytes,
        body: &mut parsed.body,
        received: &Received::default(),
        master: master_key,
    };
    Box::pin(builder.run()).await
}

#[must_use]
pub(super) async fn authorized(
    state: &Arc<ServerState>,
    master_key: Option<SecretString>,
    request: Request<Body>,
) -> Result<Request<Body>, Denied> {
    oracle_support::authorized(state, master_key, request).await
}

pub(super) fn denied_status(denied: &Denied) -> StatusCode {
    denied.response.status()
}

#[must_use]
pub(super) async fn failure_error(failure: &StageFailure) -> WireError {
    let response = stage_failure_response(failure);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[must_use]
pub(super) fn extension(token: &Request<Body>) -> UserAPIKeyAuth {
    token.extensions().get::<UserAPIKeyAuth>().cloned().unwrap()
}

#[must_use]
pub(super) fn received(request: &Request<Body>) -> Received {
    request.extensions().get::<Received>().cloned().unwrap()
}

#[must_use]
pub(super) fn principal_subject(request: &Request<Body>) -> Option<String> {
    request
        .extensions()
        .get::<AuthContext>()
        .map(|context| context.principal.subject.clone())
}

#[must_use]
pub(super) fn job<'request>(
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
