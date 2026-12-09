#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::agent_search::Settings as AgentSearchSettings;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_semantic::{EmbedError, Embedder, Vector};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::management_rbac::{AGENTS_DISABLED, FeatureName};
use rstest::rstest;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

use super::agent_read_routes;
use super::state::{AgentReadServices, AgentReadState};
use crate::agent_credentials::response::JwtAgentSettings;
use crate::agent_endpoints::agent_reads::access::{AgentAccessPolicy, AgentRegistryAccess};
use crate::agent_endpoints::agent_reads::features::{AgentFeatureError, AgentFeatureGate};
use crate::agent_endpoints::agent_reads::{
    AgentKeyRow, AgentListSettings, AgentReadError, AgentReads, AgentSpendRow,
};
use crate::agent_endpoints::health::{AgentHealthError, AgentHealthTransport};
use crate::agent_endpoints::search::AgentEmbedders;

const LIST_PATH: &str = "/v1/agents";
const MODEL_REASON: &str = "agent search needs litellm_settings.agent_search_embedding_model set to an embedding model from model_list";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn json(text: &str) -> AgentJson {
    serde_json::from_str(text).unwrap()
}

fn key(role: &str) -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert(String::from("user_role"), JsonData::String(role.to_owned()));
    fields.insert(
        String::from("api_key"),
        JsonData::String(String::from("sk-test")),
    );
    fields.insert(
        String::from("user_id"),
        JsonData::String(String::from("user-1")),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn caller(role: &str) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: String::from("caller"),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key(role))),
        },
    }
}

fn policy_agent(agent_id: &str, card: &str) -> PolicyAgent {
    let text = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"{agent_id}","agent_card_params":{card}}}"#
    );
    serde_json::from_str(&text).unwrap()
}

fn spend_row(agent_id: &str, spend: f64) -> AgentSpendRow {
    AgentSpendRow {
        agent_id: String::from(agent_id),
        spend,
    }
}

fn key_row(agent_id: &str, token: &str) -> AgentKeyRow {
    AgentKeyRow {
        agent_id: String::from(agent_id),
        token: String::from(token),
        key_alias: Some(String::from("alias-1")),
        key_name: Some(String::from("name-1")),
    }
}

#[derive(Clone)]
struct FakeSettings {
    groups: Option<Vec<String>>,
    search: AgentSearchSettings,
}

impl FakeSettings {
    fn plain() -> Self {
        Self {
            groups: None,
            search: AgentSearchSettings::default(),
        }
    }
}

impl AgentListSettings for FakeSettings {
    fn public_agent_groups(&self) -> Option<Vec<String>> {
        self.groups.clone()
    }

    fn jwt_agent_settings(&self) -> JwtAgentSettings {
        JwtAgentSettings {
            enabled: false,
            agent_id_field_set: false,
        }
    }

    fn search_settings(&self) -> AgentSearchSettings {
        self.search.clone()
    }
}

struct FakeReads {
    database: bool,
    spend: Vec<AgentSpendRow>,
    keys: Vec<AgentKeyRow>,
    failure: Option<String>,
    trace: Arc<Mutex<Vec<String>>>,
}

impl FakeReads {
    fn over(trace: &Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            database: false,
            spend: Vec::new(),
            keys: Vec::new(),
            failure: None,
            trace: Arc::clone(trace),
        }
    }

    fn record(&self, kind: &str, agent_ids: &[String]) -> Result<(), AgentReadError> {
        lock(&self.trace).push(format!("{kind}:{agent_ids:?}"));
        failure(self.failure.as_deref())
    }
}

fn matching_spend_rows(rows: &[AgentSpendRow], agent_ids: &[String]) -> Vec<AgentSpendRow> {
    rows.iter()
        .filter(|row| agent_ids.contains(&row.agent_id))
        .cloned()
        .collect()
}
fn matching_key_rows(rows: &[AgentKeyRow], agent_ids: &[String]) -> Vec<AgentKeyRow> {
    rows.iter()
        .filter(|row| agent_ids.contains(&row.agent_id))
        .cloned()
        .collect()
}

#[async_trait]
impl AgentReads for FakeReads {
    fn has_database(&self) -> bool {
        self.database
    }

    async fn spend_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentSpendRow>, AgentReadError> {
        self.record("spend", agent_ids)?;
        Ok(matching_spend_rows(&self.spend, agent_ids))
    }

    async fn key_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentKeyRow>, AgentReadError> {
        self.record("keys", agent_ids)?;
        Ok(matching_key_rows(&self.keys, agent_ids))
    }

    async fn agent_row(&self, _agent_id: &str) -> Result<Option<AgentResponse>, AgentReadError> {
        failure(self.failure.as_deref())?;
        Ok(None)
    }
}

fn failure(message: Option<&str>) -> Result<(), AgentReadError> {
    match message {
        Some(detail) => Err(AgentReadError::Database {
            detail: detail.to_owned(),
        }),
        None => Ok(()),
    }
}

#[derive(Default)]
struct FakeRegistry {
    aliases: BTreeMap<String, BTreeSet<String>>,
}

impl FakeRegistry {
    fn with_legacy(mut self, stable: &str, legacy: &str) -> Self {
        self.aliases
            .entry(String::from(stable))
            .or_default()
            .insert(String::from(legacy));
        self
    }
}

impl AgentRegistryAccess for FakeRegistry {
    fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String> {
        let mut ids = self.aliases.get(agent_id).cloned().unwrap_or_default();
        ids.insert(String::from(agent_id));
        ids
    }

    fn get_agent_by_id(&self, _agent_id: &str) -> Option<PolicyAgent> {
        None
    }
}

enum AccessMode {
    Granted(Vec<PolicyAgent>),
    Failure { status: u16, detail: String },
}

struct FakeAccess {
    mode: AccessMode,
    allowed: bool,
    trace: Arc<Mutex<Vec<String>>>,
}

impl FakeAccess {
    fn over(trace: &Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            mode: AccessMode::Granted(Vec::new()),
            allowed: false,
            trace: Arc::clone(trace),
        }
    }

    fn refusal(&self) -> Option<AgentAccessError> {
        match &self.mode {
            AccessMode::Granted(_agents) => None,
            AccessMode::Failure { status, detail } => Some(AgentAccessError::Rejected {
                status: *status,
                detail: detail.clone(),
            }),
        }
    }
}

#[async_trait]
impl AgentAccessPolicy for FakeAccess {
    async fn accessible(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Vec<PolicyAgent>, AgentAccessError> {
        lock(&self.trace).push(String::from("access"));
        match &self.mode {
            AccessMode::Granted(agents) => Ok(agents.clone()),
            AccessMode::Failure { .. } => Err(self.refusal().unwrap()),
        }
    }

    async fn allowed(
        &self,
        _agent_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, AgentAccessError> {
        if self.refusal().is_some() {
            return Err(self.refusal().unwrap());
        }
        Ok(self.allowed)
    }

    async fn resolved(&self, _auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError> {
        match &self.mode {
            AccessMode::Granted(agents) => Ok(AgentAccess::Restricted(agent_ids(agents))),
            AccessMode::Failure { .. } => Err(self.refusal().unwrap()),
        }
    }
}

fn agent_ids(agents: &[PolicyAgent]) -> BTreeSet<String> {
    agents.iter().map(|agent| agent.agent_id.clone()).collect()
}

enum FeatureMode {
    Allow,
    Deny,
    Failure,
}

struct FakeFeature {
    mode: FeatureMode,
}

#[async_trait]
impl AgentFeatureGate for FakeFeature {
    async fn check(&self, _principal: &Principal) -> Result<(), AgentFeatureError> {
        match self.mode {
            FeatureMode::Allow => Ok(()),
            FeatureMode::Deny => Err(AgentFeatureError::Denied(FeatureName::Agents)),
            FeatureMode::Failure => Err(AgentFeatureError::Privileges),
        }
    }
}

struct FakeHealth {
    statuses: BTreeMap<String, u16>,
    trace: Arc<Mutex<Vec<String>>>,
}

impl FakeHealth {
    fn over(trace: &Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            statuses: BTreeMap::new(),
            trace: Arc::clone(trace),
        }
    }
}

#[async_trait]
impl AgentHealthTransport for FakeHealth {
    async fn get_status(&self, url: &str, _timeout: Duration) -> Result<u16, AgentHealthError> {
        lock(&self.trace).push(format!("health:{url}"));
        Ok(self.statuses.get(url).copied().unwrap_or(200))
    }
}

#[derive(Clone)]
enum EmbeddingFailure {
    Http { status_code: u16, detail: String },
}

#[derive(Clone)]
struct FakeEmbedder {
    vectors: BTreeMap<String, Vector>,
    fallback: Option<Vector>,
    failure: Option<EmbeddingFailure>,
    trace: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Embedder for FakeEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vector>, EmbedError> {
        lock(&self.trace).push(format!("embed:{texts:?}"));
        if let Some(EmbeddingFailure::Http {
            status_code,
            detail,
        }) = &self.failure
        {
            return Err(EmbedError::Http {
                status_code: *status_code,
                detail: detail.clone(),
            });
        }
        texts
            .iter()
            .map(|text| {
                self.vectors
                    .get(text)
                    .cloned()
                    .or_else(|| self.fallback.clone())
                    .ok_or_else(|| EmbedError::Other(format!("no vector for {text}")))
            })
            .collect()
    }
}

struct FakeEmbedders {
    embedder: Option<FakeEmbedder>,
}

impl AgentEmbedders for FakeEmbedders {
    fn embedder_for(
        &self,
        _embedding_model: &str,
        _caller: &AuthContext,
    ) -> Option<Box<dyn Embedder>> {
        let stored = self.embedder.as_ref()?;
        Some(Box::new(stored.clone()))
    }
}

struct World {
    trace: Arc<Mutex<Vec<String>>>,
    settings: FakeSettings,
    reads: Arc<FakeReads>,
    registry: Arc<FakeRegistry>,
    access: Arc<FakeAccess>,
    features: Arc<FakeFeature>,
    health: Arc<FakeHealth>,
    embedders: Arc<FakeEmbedders>,
}

impl World {
    fn empty() -> Self {
        let trace: Arc<Mutex<Vec<String>>> = Arc::default();
        Self {
            reads: Arc::new(FakeReads::over(&trace)),
            registry: Arc::new(FakeRegistry::default()),
            access: Arc::new(FakeAccess::over(&trace)),
            features: Arc::new(FakeFeature {
                mode: FeatureMode::Allow,
            }),
            health: Arc::new(FakeHealth::over(&trace)),
            embedders: Arc::new(FakeEmbedders { embedder: None }),
            settings: FakeSettings::plain(),
            trace,
        }
    }

    fn state(&self) -> AgentReadState {
        AgentReadState::new(AgentReadServices {
            settings: Arc::new(self.settings.clone()),
            reads: Arc::<FakeReads>::clone(&self.reads),
            registry: Arc::<FakeRegistry>::clone(&self.registry),
            access: Arc::<FakeAccess>::clone(&self.access),
            features: Arc::<FakeFeature>::clone(&self.features),
            health: Arc::<FakeHealth>::clone(&self.health),
            embedders: Arc::<FakeEmbedders>::clone(&self.embedders),
        })
    }

    fn steps(&self) -> Vec<String> {
        lock(&self.trace).clone()
    }

    fn grant(&mut self, agents: Vec<PolicyAgent>) {
        self.access = Arc::new(FakeAccess {
            mode: AccessMode::Granted(agents),
            allowed: self.access.allowed,
            trace: Arc::clone(&self.trace),
        });
    }

    fn deny(&mut self, mode: FeatureMode) {
        self.features = Arc::new(FakeFeature { mode });
    }

    fn with_database(&mut self, reads: FakeReads) {
        self.reads = Arc::new(reads);
    }

    fn with_health(&mut self, health: FakeHealth) {
        self.health = Arc::new(health);
    }

    fn with_embedder(
        &mut self,
        vectors: BTreeMap<String, Vector>,
        fallback: Option<Vector>,
        failure: Option<EmbeddingFailure>,
    ) {
        self.embedders = Arc::new(FakeEmbedders {
            embedder: Some(FakeEmbedder {
                vectors,
                fallback,
                failure,
                trace: Arc::clone(&self.trace),
            }),
        });
    }

    fn with_groups(&mut self, groups: Option<Vec<String>>) {
        self.settings.groups = groups;
    }

    fn with_search_model(&mut self, model: &str) {
        self.settings.search.embedding_model = Some(String::from(model));
    }
}

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn agents(&self) -> Vec<AgentJson> {
        self.json()
    }
}

async fn get(state: AgentReadState, uri: &str, caller: Option<&AuthContext>) -> Reply {
    let mut request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    let response = agent_read_routes(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        body: bytes.to_vec(),
    }
}

#[derive(Deserialize)]
struct TestErrorBody {
    detail: TestDetail,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TestDetail {
    Text(String),
    Object { error: String },
}

#[derive(Deserialize)]
struct ValidationReply {
    detail: Vec<ValidationIssueReply>,
}

#[derive(Deserialize)]
struct ValidationIssueReply {
    #[serde(rename = "type")]
    kind: String,
    loc: [String; 2],
    msg: String,
}

#[derive(Deserialize)]
struct SearchErrorReply {
    detail: SearchErrorDetail,
}

#[derive(Deserialize)]
struct SearchErrorDetail {
    error: String,
    message: String,
}

fn response_agent_ids(agents: &[AgentJson]) -> Vec<String> {
    agents
        .iter()
        .map(|agent| agent["agent_id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn route_requires_an_authenticated_caller() {
    let world = World::empty();
    let reply = get(world.state(), LIST_PATH, None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(world.steps().is_empty());
}

#[tokio::test]
async fn route_answers_401_before_a_bad_query_value() {
    let world = World::empty();
    let reply = get(world.state(), "/v1/agents?top_k=0&query=", None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::top_k_min(
    "?top_k=0",
    "greater_than_equal",
    "top_k",
    "Input should be greater than or equal to 1"
)]
#[case::top_k_max(
    "?top_k=101",
    "less_than_equal",
    "top_k",
    "Input should be less than or equal to 100"
)]
#[case::top_k_type(
    "?top_k=abc",
    "int_parsing",
    "top_k",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::query_empty(
    "?query=",
    "string_too_short",
    "query",
    "String should have at least 1 character"
)]
#[case::health_type(
    "?health_check=maybe",
    "bool_parsing",
    "health_check",
    "Input should be a valid boolean, unable to interpret input"
)]
#[case::last_value_wins(
    "?top_k=5&top_k=0",
    "greater_than_equal",
    "top_k",
    "Input should be greater than or equal to 1"
)]
#[tokio::test]
async fn route_answers_422_for_a_bad_query_value(
    #[case] suffix: &str,
    #[case] kind: &str,
    #[case] name: &str,
    #[case] message: &str,
) {
    let world = World::empty();
    let uri = format!("{LIST_PATH}{suffix}");
    let reply = get(world.state(), &uri, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let body: ValidationReply = reply.json();
    assert_eq!(body.detail.len(), 1);
    let issue = body.detail.first().unwrap();
    assert_eq!(issue.kind, kind);
    assert_eq!(issue.loc, [String::from("query"), String::from(name)]);
    assert_eq!(issue.msg, message);
}

#[tokio::test]
async fn route_validates_before_the_feature_check() {
    let mut world = World::empty();
    world.deny(FeatureMode::Deny);
    let reply = get(
        world.state(),
        "/v1/agents?top_k=0",
        Some(&caller("internal_user")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[rstest]
#[case::yes("?health_check=yes")]
#[case::upper_true("?health_check=TRUE")]
#[case::one("?health_check=1")]
#[case::off("?health_check=off")]
#[case::top_k_min("?top_k=1")]
#[case::top_k_max("?top_k=100")]
#[tokio::test]
async fn route_accepts_the_python_spellings_and_top_k_bounds(#[case] suffix: &str) {
    let world = World::empty();
    let uri = format!("{LIST_PATH}{suffix}");
    let reply = get(world.state(), &uri, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.agents().is_empty());
}

#[tokio::test]
async fn route_serves_the_list_and_the_by_id_paths() {
    let world = World::empty();
    let list = get(world.state(), LIST_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(list.status, StatusCode::OK);
    let by_id = get(
        world.state(),
        "/v1/agents/agent-1",
        Some(&caller("internal_user")),
    )
    .await;
    assert_ne!(by_id.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn route_answers_the_feature_denial_as_a_403_object() {
    let mut world = World::empty();
    world.deny(FeatureMode::Deny);
    let reply = get(world.state(), LIST_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let body: TestErrorBody = reply.json();
    match body.detail {
        TestDetail::Object { error } => assert_eq!(error, AGENTS_DISABLED),
        TestDetail::Text(text) => panic!("the denial is an object, got {text}"),
    }
    assert!(world.steps().is_empty());
}

#[tokio::test]
async fn route_answers_a_feature_privilege_failure_as_a_wrapped_500() {
    let mut world = World::empty();
    world.deny(FeatureMode::Failure);
    let reply = get(world.state(), LIST_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let body: TestErrorBody = reply.json();
    match body.detail {
        TestDetail::Object { error } => {
            assert_eq!(
                error,
                "Internal server error: the admin privilege check failed"
            );
        }
        TestDetail::Text(text) => panic!("the 500 detail is an object, got {text}"),
    }
}

#[tokio::test]
async fn route_answers_the_access_error_status_and_detail() {
    let mut world = World::empty();
    world.access = Arc::new(FakeAccess {
        mode: AccessMode::Failure {
            status: 403,
            detail: String::from("not granted"),
        },
        allowed: false,
        trace: Arc::clone(&world.trace),
    });
    let reply = get(world.state(), LIST_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let body: TestErrorBody = reply.json();
    match body.detail {
        TestDetail::Text(text) => assert_eq!(text, "not granted"),
        TestDetail::Object { error } => panic!("the access detail is a string, got {error}"),
    }
}

#[tokio::test]
async fn route_wraps_an_unexpected_read_failure() {
    let mut world = World::empty();
    world.grant(vec![policy_agent("agent-1", "{}")]);
    world.with_database(FakeReads {
        database: true,
        failure: Some(String::from("boom")),
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), LIST_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let body: TestErrorBody = reply.json();
    match body.detail {
        TestDetail::Object { error } => {
            assert_eq!(error, "Internal server error: boom");
        }
        TestDetail::Text(text) => panic!("the wrapper detail is an object, got {text}"),
    }
}

#[tokio::test]
async fn flow_runs_the_steps_in_litellm_order() {
    let mut world = World::empty();
    world.grant(vec![
        policy_agent("agent-1", r#"{"url":"https://agent-1.example/health"}"#),
        policy_agent("agent-2", "{}"),
    ]);
    world.with_groups(Some(vec![String::from("agent-2")]));
    world.with_database(FakeReads {
        database: true,
        spend: vec![spend_row("agent-2", 3.5)],
        keys: vec![key_row("agent-2", "hashed-2")],
        ..FakeReads::over(&world.trace)
    });
    world.with_health(FakeHealth {
        statuses: BTreeMap::from([(String::from("https://agent-1.example/health"), 500)]),
        ..FakeHealth::over(&world.trace)
    });
    let reply = get(
        world.state(),
        "/v1/agents?health_check=true",
        Some(&caller("internal_user")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        world.steps(),
        vec![
            "access",
            "spend:[\"agent-1\", \"agent-2\"]",
            "keys:[\"agent-1\", \"agent-2\"]",
            "health:https://agent-1.example/health",
        ]
    );
    let agents = reply.agents();
    assert_eq!(response_agent_ids(&agents), vec![String::from("agent-2")]);
    assert_eq!(agents[0]["spend"], json("3.5"));
    assert_eq!(agents[0]["litellm_params"]["is_public"], json("true"));
    assert_eq!(agents[0]["keys"], json("null"));
}

#[tokio::test]
async fn flow_skips_the_joins_without_a_database() {
    let mut world = World::empty();
    world.grant(vec![policy_agent(
        "agent-1",
        r#"{"url":"https://agent-1.example/health"}"#,
    )]);
    let reply = get(world.state(), LIST_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(world.steps(), vec![String::from("access")]);
    assert_eq!(reply.agents()[0]["spend"], json("null"));
}

#[tokio::test]
async fn flow_redacts_the_params_map_for_a_non_admin() {
    let mut world = World::empty();
    let source: PolicyAgent = serde_json::from_str(
        r#"{"agent_id":"agent-1","agent_name":"agent-1","agent_card_params":{},"litellm_params":{"api_key":"sk-live"}}"#,
    )
    .unwrap();
    world.grant(vec![source]);
    world.with_database(FakeReads {
        database: true,
        keys: vec![key_row("agent-1", "hashed-1")],
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), LIST_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let agents = reply.agents();
    assert_eq!(
        agents[0]["litellm_params"]["api_key"],
        json(r#""REDACTED_BY_LITELM""#)
    );
    assert_eq!(agents[0]["keys"], json("null"));
    assert_eq!(agents[0]["static_headers"], json("null"));
}

#[tokio::test]
async fn flow_keeps_the_managed_fields_for_a_proxy_admin() {
    let mut world = World::empty();
    let mut source = policy_agent("agent-1", "{}");
    source.static_headers = Some(BTreeMap::from([(
        String::from("x-static"),
        String::from("on"),
    )]));
    world.grant(vec![source]);
    world.with_database(FakeReads {
        database: true,
        keys: vec![key_row("agent-1", "hashed-1")],
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), LIST_PATH, Some(&caller("proxy_admin"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let agents = reply.agents();
    assert_eq!(agents[0]["static_headers"], json(r#"{"x-static":"on"}"#));
    assert_eq!(agents[0]["keys"][0]["token"], json(r#""hashed-1""#));
}

#[tokio::test]
async fn flow_strips_the_managed_fields_from_an_admin_viewer() {
    let mut world = World::empty();
    let mut source = policy_agent("agent-1", "{}");
    source.static_headers = Some(BTreeMap::from([(
        String::from("x-static"),
        String::from("on"),
    )]));
    world.grant(vec![source]);
    let reply = get(
        world.state(),
        LIST_PATH,
        Some(&caller("proxy_admin_viewer")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let agents = reply.agents();
    assert_eq!(agents[0]["static_headers"], json("null"));
}

#[tokio::test]
async fn flow_keeps_agents_without_a_url_after_the_healthy_ones() {
    let mut world = World::empty();
    world.grant(vec![
        policy_agent("agent-1", "{}"),
        policy_agent("agent-2", r#"{"url":"https://agent-2.example/health"}"#),
        policy_agent("agent-3", r#"{"url":"https://agent-3.example/health"}"#),
    ]);
    world.with_health(FakeHealth {
        statuses: BTreeMap::from([
            (String::from("https://agent-2.example/health"), 500),
            (String::from("https://agent-3.example/health"), 200),
        ]),
        ..FakeHealth::over(&world.trace)
    });
    let reply = get(
        world.state(),
        "/v1/agents?health_check=true",
        Some(&caller("internal_user")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        response_agent_ids(&reply.agents()),
        vec![String::from("agent-3"), String::from("agent-1")]
    );
}

#[tokio::test]
async fn flow_answers_400_without_an_embedding_model() {
    let mut world = World::empty();
    world.grant(vec![policy_agent("agent-1", "{}")]);
    let accepted = get(world.state(), LIST_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(accepted.status, StatusCode::OK);
    let refused = get(
        world.state(),
        "/v1/agents?query=planner",
        Some(&caller("internal_user")),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    let body: SearchErrorReply = refused.json();
    assert_eq!(body.detail.error, "agent_search_not_configured");
    assert_eq!(body.detail.message, MODEL_REASON);
}

#[tokio::test]
async fn flow_ranks_the_agents_and_sets_the_score() {
    let mut world = World::empty();
    world.grant(vec![
        policy_agent("agent-1", "{}"),
        policy_agent("agent-2", "{}"),
    ]);
    world.with_search_model("embed-1");
    world.with_embedder(
        BTreeMap::from([
            (String::from("agent-2"), vec![1.0_f64, 0.0_f64]),
            (String::from("agent-1"), vec![0.0_f64, 1.0_f64]),
            (String::from("planner query"), vec![1.0_f64, 0.0_f64]),
        ]),
        None,
        None,
    );
    let reply = get(
        world.state(),
        "/v1/agents?query=planner+query",
        Some(&caller("internal_user")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let agents = reply.agents();
    assert_eq!(
        response_agent_ids(&agents),
        vec![String::from("agent-2"), String::from("agent-1")]
    );
    assert_eq!(agents[0]["search_score"], json("1"));
    assert_eq!(agents[1]["search_score"], json("0"));
}

#[tokio::test]
async fn flow_passes_an_embedding_http_error_through() {
    let mut world = World::empty();
    world.grant(vec![policy_agent("agent-1", "{}")]);
    world.with_search_model("embed-1");
    world.with_embedder(
        BTreeMap::new(),
        None,
        Some(EmbeddingFailure::Http {
            status_code: 401,
            detail: String::from("no key"),
        }),
    );
    let reply = get(
        world.state(),
        "/v1/agents?query=planner",
        Some(&caller("internal_user")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let body: TestErrorBody = reply.json();
    match body.detail {
        TestDetail::Text(text) => assert_eq!(text, "no key"),
        TestDetail::Object { error } => panic!("the embedding detail is a string, got {error}"),
    }
}

#[tokio::test]
async fn flow_keeps_the_default_top_k_of_five() {
    let mut world = World::empty();
    let agents: Vec<PolicyAgent> = (1..=6)
        .map(|index| policy_agent(&format!("agent-{index}"), "{}"))
        .collect();
    world.grant(agents);
    world.with_search_model("embed-1");
    world.with_embedder(BTreeMap::new(), Some(vec![1.0_f64, 0.0_f64]), None);
    let reply = get(
        world.state(),
        "/v1/agents?query=planner",
        Some(&caller("internal_user")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.agents().len(), 5);
}
