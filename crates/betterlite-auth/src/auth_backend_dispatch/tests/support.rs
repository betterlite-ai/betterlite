use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::decisions::Json;
use secrecy::SecretString;
use tracing::field::{Field, Visit};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

use crate::agent_identity::error::AgentIdentityError;
use crate::agent_policy::ManagedAgentContext;
use crate::auth_backend_dispatch::claims::VerifiedClaims;
use crate::auth_backend_dispatch::ports::{
    AccountEmail, AccountLookup, AccountQuery, AgentIdentity, AuthBackend, AuthenticatedKey,
    ClaimsVerification, IdentityEvidence, JwtKeyMapping, LookupFailure, MappingOutcome, ModelFacts,
    ModelRequest, ModelResolver, PendingAutoRegister, ProjectLookup, RegistrationIdentity,
    RequestContext, UserBudgets,
};
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_prefetch::rows::CachedProject;
use crate::jwt_claims::TypedValue;
use crate::jwt_claims::settings::JwtAuthSettings;
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

pub(super) fn secret(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

pub(super) fn token(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let mut map = BTreeMap::new();
    for (name, value) in fields {
        map.insert((*name).to_owned(), JsonData::String((*value).to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(map)).unwrap()
}

pub(super) fn user(text: &str) -> LiteLLMUserTable {
    serde_json::from_str(text).unwrap()
}

pub(super) fn project(text: &str) -> CachedProject {
    serde_json::from_str(text).unwrap()
}

pub(super) fn claims(text: &str) -> VerifiedClaims {
    claims_with(text, JwtAuthSettings::default())
}

// The claim names LiteLLM reads user_id and user_email through when an operator configures them.
pub(super) fn identity_claims(text: &str) -> VerifiedClaims {
    let mut settings = JwtAuthSettings::default();
    identity_field_names(&mut settings);
    claims_with(text, settings)
}

fn identity_field_names(settings: &mut JwtAuthSettings) {
    settings.user_id_jwt_field = Some("sub".to_owned());
    settings.user_email_jwt_field = Some("email".to_owned());
}

fn claims_with(text: &str, settings: JwtAuthSettings) -> VerifiedClaims {
    let parsed: TypedValue = serde_json::from_str(text).unwrap();
    VerifiedClaims::new(parsed, settings, Vec::new())
}

#[derive(Clone, Default)]
pub(super) struct Recorder {
    calls: Arc<Mutex<Vec<&'static str>>>,
}

impl Recorder {
    pub(super) fn record(&self, call: &'static str) {
        self.calls.lock().unwrap().push(call);
    }

    pub(super) fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct SeenRequest {
    pub(super) route: String,
    pub(super) method: Option<String>,
    pub(super) authorization: Option<String>,
    pub(super) body_model: Option<String>,
}

pub(super) struct FakeBackend {
    pub(super) recorder: Recorder,
    pub(super) token: UserAPIKeyAuth,
    pub(super) user_object: Option<LiteLLMUserTable>,
    pub(super) is_proxy_admin: bool,
    pub(super) failure: Option<AgentIdentityError>,
    pub(super) seen: Arc<Mutex<Option<SeenRequest>>>,
}

impl FakeBackend {
    pub(super) fn new(recorder: Recorder, token: UserAPIKeyAuth) -> Self {
        Self {
            recorder,
            token,
            user_object: None,
            is_proxy_admin: false,
            failure: None,
            seen: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl AuthBackend for FakeBackend {
    async fn jwt(
        &self,
        _token: SecretString,
        request: RequestContext<'_>,
    ) -> Result<AuthenticatedKey, AgentIdentityError> {
        self.recorder.record("backend");
        let body_model = request.body.get("model").and_then(|value| match value {
            Json::Text(model) => Some(model.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        });
        *self.seen.lock().unwrap() = Some(SeenRequest {
            route: request.route.to_owned(),
            method: request.method.map(str::to_owned),
            authorization: request.headers.get("authorization").cloned(),
            body_model,
        });
        if let Some(error) = self.failure.clone() {
            return Err(error);
        }
        Ok(AuthenticatedKey {
            token: self.token.clone(),
            user_object: self.user_object.clone(),
            is_proxy_admin: self.is_proxy_admin,
        })
    }
}

pub(super) struct FakeVerification {
    pub(super) recorder: Recorder,
    pub(super) claims: VerifiedClaims,
}

impl FakeVerification {
    pub(super) fn new(recorder: Recorder, claims: VerifiedClaims) -> Self {
        Self { recorder, claims }
    }
}

#[async_trait]
impl ClaimsVerification for FakeVerification {
    async fn verify(&self, _token: &SecretString) -> Result<VerifiedClaims, AuthFailure> {
        self.recorder.record("verify");
        Ok(self.claims.clone())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct SeenIdentity {
    pub(super) team_id: Option<String>,
    pub(super) user_id: Option<String>,
    pub(super) org_id: Option<String>,
    pub(super) end_user_id: Option<String>,
    pub(super) agent_id: Option<String>,
}

pub(super) struct FakeMapping {
    pub(super) recorder: Recorder,
    pub(super) outcome: MappingOutcome,
    pub(super) registered: Option<UserAPIKeyAuth>,
    pub(super) failure: Option<AgentIdentityError>,
    pub(super) sentinel: Arc<Mutex<Option<(String, String, f64)>>>,
    pub(super) identity: Arc<Mutex<Option<SeenIdentity>>>,
}

impl FakeMapping {
    pub(super) fn new(recorder: Recorder, outcome: MappingOutcome) -> Self {
        Self {
            recorder,
            outcome,
            registered: None,
            failure: None,
            sentinel: Arc::new(Mutex::new(None)),
            identity: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl JwtKeyMapping for FakeMapping {
    async fn resolve(
        &self,
        _claims: &VerifiedClaims,
    ) -> Result<MappingOutcome, AgentIdentityError> {
        self.recorder.record("mapping");
        if let Some(error) = self.failure.clone() {
            return Err(error);
        }
        Ok(self.outcome.clone())
    }

    async fn remember_proxy_admin(
        &self,
        cache_key: &str,
        value: &str,
        ttl: f64,
    ) -> Result<(), AgentIdentityError> {
        self.recorder.record("sentinel");
        *self.sentinel.lock().unwrap() = Some((cache_key.to_owned(), value.to_owned(), ttl));
        Ok(())
    }

    async fn register_after_policy(
        &self,
        _pending: &PendingAutoRegister,
        identity: RegistrationIdentity<'_>,
    ) -> Result<Option<UserAPIKeyAuth>, AgentIdentityError> {
        self.recorder.record("register");
        *self.identity.lock().unwrap() = Some(SeenIdentity {
            team_id: identity.team_id.map(str::to_owned),
            user_id: identity.user_id.map(str::to_owned),
            org_id: identity.org_id.map(str::to_owned),
            end_user_id: identity.end_user_id.map(str::to_owned),
            agent_id: identity.agent_id.map(str::to_owned),
        });
        if let Some(error) = self.failure.clone() {
            return Err(error);
        }
        Ok(self.registered.clone())
    }
}

pub(super) struct FakeAgents {
    pub(super) recorder: Recorder,
    pub(super) agent: Option<ManagedAgentContext>,
}

impl FakeAgents {
    pub(super) fn new(recorder: Recorder, agent: Option<ManagedAgentContext>) -> Self {
        Self { recorder, agent }
    }
}

#[async_trait]
impl AgentIdentity for FakeAgents {
    async fn resolve(
        &self,
        _claims: &VerifiedClaims,
    ) -> Result<Option<ManagedAgentContext>, AgentIdentityError> {
        self.recorder.record("agents");
        Ok(self.agent.clone())
    }

    async fn record(
        &self,
        _agent: &ManagedAgentContext,
    ) -> Result<IdentityEvidence, AgentIdentityError> {
        Ok(IdentityEvidence)
    }
}

pub(super) struct FakeUsers {
    pub(super) recorder: Recorder,
    pub(super) result: Result<Option<AccountEmail>, LookupFailure>,
    pub(super) query: Arc<Mutex<Option<(String, String)>>>,
}

impl FakeUsers {
    pub(super) fn new(
        recorder: Recorder,
        result: Result<Option<AccountEmail>, LookupFailure>,
    ) -> Self {
        Self {
            recorder,
            result,
            query: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl AccountLookup for FakeUsers {
    async fn find(&self, query: AccountQuery<'_>) -> Result<Option<AccountEmail>, LookupFailure> {
        self.recorder.record("users");
        *self.query.lock().unwrap() = Some((query.user_id.to_owned(), query.user_email.to_owned()));
        self.result.clone()
    }
}

pub(super) struct FakeProjects {
    pub(super) recorder: Recorder,
    pub(super) project: Option<CachedProject>,
}

impl FakeProjects {
    pub(super) fn new(recorder: Recorder, project: Option<CachedProject>) -> Self {
        Self { recorder, project }
    }
}

#[async_trait]
impl ProjectLookup for FakeProjects {
    async fn find(&self, _project_id: &str) -> Result<Option<CachedProject>, AuthFailure> {
        self.recorder.record("projects");
        Ok(self.project.clone())
    }
}

pub(super) struct FakeModels {
    pub(super) recorder: Recorder,
    pub(super) facts: ModelFacts,
    pub(super) team_id: Arc<Mutex<Option<String>>>,
}

impl FakeModels {
    pub(super) fn new(recorder: Recorder, facts: ModelFacts) -> Self {
        Self {
            recorder,
            facts,
            team_id: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl ModelResolver for FakeModels {
    async fn resolve(&self, request: ModelRequest<'_>) -> Result<ModelFacts, AuthFailure> {
        self.recorder.record("models");
        *self.team_id.lock().unwrap() = request.team_id.map(str::to_owned);
        Ok(self.facts.clone())
    }
}

pub(super) struct FakeBudgets {
    pub(super) recorder: Recorder,
    pub(super) failure: Option<AuthFailure>,
    pub(super) seen: Arc<Mutex<Vec<String>>>,
}

impl FakeBudgets {
    pub(super) fn new(recorder: Recorder, failure: Option<AuthFailure>) -> Self {
        Self {
            recorder,
            failure,
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl UserBudgets for FakeBudgets {
    async fn check(&self, _token: &UserAPIKeyAuth, models: &[String]) -> Result<(), AuthFailure> {
        self.recorder.record("budgets");
        *self.seen.lock().unwrap() = models.to_vec();
        if let Some(failure) = self.failure.clone() {
            return Err(failure);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Logged {
    pub(super) level: Level,
    pub(super) message: String,
}

#[derive(Clone, Default)]
pub(super) struct EventLog(Arc<Mutex<Vec<Logged>>>);

impl EventLog {
    pub(super) fn at(&self, level: Level) -> Vec<Logged> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.level == level)
            .cloned()
            .collect()
    }

    pub(super) fn messages(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.message.clone())
            .collect()
    }
}

impl<S: Subscriber> Layer<S> for EventLog {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let mut fields = MessageFields::default();
        event.record(&mut fields);
        if let Some(message) = fields.message {
            self.0.lock().unwrap().push(Logged {
                level: *event.metadata().level(),
                message,
            });
        }
    }
}

#[derive(Default)]
struct MessageFields {
    message: Option<String>,
}

impl Visit for MessageFields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        }
    }
}

pub(super) fn capture_log() -> (EventLog, DefaultGuard) {
    let log = EventLog::default();
    let guard = set_default(tracing_subscriber::registry().with(log.clone()));
    (log, guard)
}
