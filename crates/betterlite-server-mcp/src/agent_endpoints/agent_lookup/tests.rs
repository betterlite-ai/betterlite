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
use betterlite_semantic::Embedder;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::management_rbac::{AGENTS_DISABLED, FeatureName};
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

use crate::agent_credentials::REDACTED_BY_LITELM;
use crate::agent_credentials::response::JwtAgentSettings;
use crate::agent_endpoints::agent_listing::agent_read_routes;
use crate::agent_endpoints::agent_listing::state::{AgentReadServices, AgentReadState};
use crate::agent_endpoints::agent_reads::access::{AgentAccessPolicy, AgentRegistryAccess};
use crate::agent_endpoints::agent_reads::features::{AgentFeatureError, AgentFeatureGate};
use crate::agent_endpoints::agent_reads::{
    AgentKeyRow, AgentListSettings, AgentReadError, AgentReads, AgentSpendRow,
};
use crate::agent_endpoints::health::{AgentHealthError, AgentHealthTransport};
use crate::agent_endpoints::search::AgentEmbedders;

const AGENT_PATH: &str = "/v1/agents/agent-1";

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

fn policy_agent(agent_id: &str) -> PolicyAgent {
    let text = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"{agent_id}","agent_card_params":{{}}}}"#
    );
    serde_json::from_str(&text).unwrap()
}

fn core_agent(agent_id: &str) -> AgentResponse {
    let text = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"{agent_id}","agent_card_params":{{}}}}"#
    );
    serde_json::from_str(&text).unwrap()
}

fn key_row(agent_id: &str, token: &str) -> AgentKeyRow {
    AgentKeyRow {
        agent_id: String::from(agent_id),
        token: String::from(token),
        key_alias: Some(String::from("alias-1")),
        key_name: Some(String::from("name-1")),
    }
}

fn failure(message: Option<&str>) -> Result<(), AgentReadError> {
    message.map_or(Ok(()), |detail| {
        Err(AgentReadError::Database {
            detail: detail.to_owned(),
        })
    })
}

struct FakeSettings;

impl AgentListSettings for FakeSettings {
    fn public_agent_groups(&self) -> Option<Vec<String>> {
        None
    }

    fn jwt_agent_settings(&self) -> JwtAgentSettings {
        JwtAgentSettings {
            enabled: false,
            agent_id_field_set: false,
        }
    }

    fn search_settings(&self) -> AgentSearchSettings {
        AgentSearchSettings::default()
    }
}

struct FakeReads {
    database: bool,
    rows: BTreeMap<String, AgentResponse>,
    keys: Vec<AgentKeyRow>,
    row_failure: Option<String>,
    key_failure: Option<String>,
    trace: Arc<Mutex<Vec<String>>>,
}

impl FakeReads {
    fn over(trace: &Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            database: false,
            rows: BTreeMap::new(),
            keys: Vec::new(),
            row_failure: None,
            key_failure: None,
            trace: Arc::clone(trace),
        }
    }
}

#[async_trait]
impl AgentReads for FakeReads {
    fn has_database(&self) -> bool {
        self.database
    }

    async fn spend_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentSpendRow>, AgentReadError> {
        lock(&self.trace).push(format!("spend:{agent_ids:?}"));
        Ok(Vec::new())
    }

    async fn key_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentKeyRow>, AgentReadError> {
        lock(&self.trace).push(format!("keys:{agent_ids:?}"));
        failure(self.key_failure.as_deref())?;
        Ok(self
            .keys
            .iter()
            .filter(|row| agent_ids.contains(&row.agent_id))
            .cloned()
            .collect())
    }

    async fn agent_row(&self, agent_id: &str) -> Result<Option<AgentResponse>, AgentReadError> {
        lock(&self.trace).push(format!("row:{agent_id}"));
        failure(self.row_failure.as_deref())?;
        Ok(self.rows.get(agent_id).cloned())
    }
}

#[derive(Default)]
struct FakeRegistry {
    agents: BTreeMap<String, PolicyAgent>,
    aliases: BTreeMap<String, BTreeSet<String>>,
}

impl FakeRegistry {
    fn with_agent(mut self, lookup_id: &str, agent: PolicyAgent) -> Self {
        self.agents.insert(String::from(lookup_id), agent);
        self
    }

    fn with_alias(mut self, stable: &str, alias: &str) -> Self {
        self.aliases
            .entry(String::from(stable))
            .or_default()
            .insert(String::from(alias));
        self
    }
}

impl AgentRegistryAccess for FakeRegistry {
    fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String> {
        let mut ids = self.aliases.get(agent_id).cloned().unwrap_or_default();
        ids.insert(String::from(agent_id));
        ids
    }

    fn get_agent_by_id(&self, agent_id: &str) -> Option<PolicyAgent> {
        self.agents.get(agent_id).cloned()
    }
}

enum AllowedMode {
    Granted(bool),
    Refused { status: u16, detail: String },
}

struct FakeAccess {
    allowed: AllowedMode,
    trace: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl AgentAccessPolicy for FakeAccess {
    async fn accessible(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Vec<PolicyAgent>, AgentAccessError> {
        Ok(Vec::new())
    }

    async fn allowed(
        &self,
        _agent_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, AgentAccessError> {
        lock(&self.trace).push(String::from("allowed"));
        match &self.allowed {
            AllowedMode::Granted(value) => Ok(*value),
            AllowedMode::Refused { status, detail } => Err(AgentAccessError::Rejected {
                status: *status,
                detail: detail.clone(),
            }),
        }
    }

    async fn resolved(&self, _auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError> {
        Ok(AgentAccess::Restricted(BTreeSet::new()))
    }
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
            FeatureMode::Deny => Err(AgentFeatureError::Denied(Box::new(FeatureName::Agents))),
            FeatureMode::Failure => Err(AgentFeatureError::Privileges),
        }
    }
}

struct NoHealth;

#[async_trait]
impl AgentHealthTransport for NoHealth {
    async fn get_status(&self, _url: &str, _timeout: Duration) -> Result<u16, AgentHealthError> {
        Ok(200)
    }
}

struct NoEmbedders;

impl AgentEmbedders for NoEmbedders {
    fn embedder_for(
        &self,
        _embedding_model: &str,
        _caller: &AuthContext,
    ) -> Option<Box<dyn Embedder>> {
        None
    }
}

struct World {
    trace: Arc<Mutex<Vec<String>>>,
    reads: Arc<FakeReads>,
    registry: Arc<FakeRegistry>,
    access: Arc<FakeAccess>,
    features: Arc<FakeFeature>,
}

impl World {
    fn empty() -> Self {
        let trace: Arc<Mutex<Vec<String>>> = Arc::default();
        Self {
            reads: Arc::new(FakeReads::over(&trace)),
            registry: Arc::default(),
            access: Arc::new(FakeAccess {
                allowed: AllowedMode::Granted(false),
                trace: Arc::clone(&trace),
            }),
            features: Arc::new(FakeFeature {
                mode: FeatureMode::Allow,
            }),
            trace,
        }
    }

    fn state(&self) -> AgentReadState {
        AgentReadState::new(AgentReadServices {
            settings: Arc::new(FakeSettings),
            reads: Arc::<FakeReads>::clone(&self.reads),
            registry: Arc::<FakeRegistry>::clone(&self.registry),
            access: Arc::<FakeAccess>::clone(&self.access),
            features: Arc::<FakeFeature>::clone(&self.features),
            health: Arc::new(NoHealth),
            embedders: Arc::new(NoEmbedders),
        })
    }

    fn steps(&self) -> Vec<String> {
        lock(&self.trace).clone()
    }

    fn grant(&mut self, allowed: bool) {
        self.access = Arc::new(FakeAccess {
            allowed: AllowedMode::Granted(allowed),
            trace: Arc::clone(&self.trace),
        });
    }

    fn refuse_access(&mut self, status: u16, detail: &str) {
        self.access = Arc::new(FakeAccess {
            allowed: AllowedMode::Refused {
                status,
                detail: String::from(detail),
            },
            trace: Arc::clone(&self.trace),
        });
    }

    fn deny(&mut self, mode: FeatureMode) {
        self.features = Arc::new(FakeFeature { mode });
    }

    fn with_reads(&mut self, reads: FakeReads) {
        self.reads = Arc::new(reads);
    }

    fn with_registry(&mut self, registry: FakeRegistry) {
        self.registry = Arc::new(registry);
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

fn detail_text(reply: &Reply) -> String {
    let body: TestErrorBody = reply.json();
    match body.detail {
        TestDetail::Text(text) => text,
        TestDetail::Object { error } => panic!("the detail is a string, got {error}"),
    }
}

#[tokio::test]
async fn lookup_requires_an_authenticated_caller() {
    let world = World::empty();
    let reply = get(world.state(), AGENT_PATH, None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(world.steps().is_empty());
}

#[tokio::test]
async fn lookup_answers_the_feature_denial_as_a_403_object() {
    let mut world = World::empty();
    world.deny(FeatureMode::Deny);
    let reply = get(world.state(), AGENT_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let body: TestErrorBody = reply.json();
    match body.detail {
        TestDetail::Object { error } => assert_eq!(error, AGENTS_DISABLED),
        TestDetail::Text(text) => panic!("the denial is an object, got {text}"),
    }
    assert!(world.steps().is_empty());
}

#[tokio::test]
async fn lookup_answers_a_feature_privilege_failure_as_a_plain_500() {
    let mut world = World::empty();
    world.deny(FeatureMode::Failure);
    let reply = get(world.state(), AGENT_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail_text(&reply), "the admin privilege check failed");
}

#[tokio::test]
async fn lookup_forbids_a_non_admin_before_the_database_check() {
    let mut world = World::empty();
    world.grant(false);
    let reply = get(world.state(), AGENT_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        detail_text(&reply),
        "Agent 'agent-1' is not allowed for your key/team. Contact proxy admin for access."
    );
    assert_eq!(world.steps(), vec![String::from("allowed")]);
}

#[tokio::test]
async fn lookup_passes_the_access_error_status_and_detail() {
    let mut world = World::empty();
    world.refuse_access(403, "not granted");
    let reply = get(world.state(), AGENT_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(detail_text(&reply), "not granted");
}

#[tokio::test]
async fn lookup_lets_a_granted_user_reach_the_database() {
    let mut world = World::empty();
    world.grant(true);
    let reply = get(world.state(), AGENT_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail_text(&reply), "Prisma client not initialized");
    assert_eq!(world.steps(), vec![String::from("allowed")]);
}

#[rstest]
#[case::admin("proxy_admin")]
#[case::viewer("proxy_admin_viewer")]
#[tokio::test]
async fn lookup_skips_the_allowed_check_for_an_admin_view(#[case] role: &str) {
    let world = World::empty();
    let reply = get(world.state(), AGENT_PATH, Some(&caller(role))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail_text(&reply), "Prisma client not initialized");
    assert!(world.steps().is_empty());
}

#[tokio::test]
async fn lookup_answers_404_for_an_unknown_agent() {
    let mut world = World::empty();
    world.with_reads(FakeReads {
        database: true,
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), AGENT_PATH, Some(&caller("proxy_admin"))).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(detail_text(&reply), "Agent with ID agent-1 not found");
    assert_eq!(world.steps(), vec![String::from("row:agent-1")]);
}

#[tokio::test]
async fn lookup_finds_a_legacy_id_and_refreshes_by_the_exact_id() {
    let mut world = World::empty();
    let registry = FakeRegistry::default().with_agent("legacy-1", policy_agent("agent-1"));
    world.with_registry(registry);
    let mut row = core_agent("agent-1");
    row.spend = Some(Decimal::new(25, 1));
    world.with_reads(FakeReads {
        database: true,
        rows: BTreeMap::from([(String::from("agent-1"), row)]),
        ..FakeReads::over(&world.trace)
    });
    let reply = get(
        world.state(),
        "/v1/agents/legacy-1",
        Some(&caller("proxy_admin")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: AgentJson = reply.json();
    assert_eq!(body["agent_id"], json(r#""agent-1""#));
    assert_eq!(body["spend"], json("null"));
    assert_eq!(
        world.steps(),
        vec![
            String::from("row:legacy-1"),
            String::from("keys:[\"agent-1\"]"),
        ]
    );
}

#[tokio::test]
async fn lookup_refreshes_the_spend_over_the_exact_id() {
    let mut world = World::empty();
    world.with_registry(FakeRegistry::default().with_agent("agent-1", policy_agent("agent-1")));
    let mut row = core_agent("agent-1");
    row.spend = Some(Decimal::new(25, 1));
    world.with_reads(FakeReads {
        database: true,
        rows: BTreeMap::from([(String::from("agent-1"), row)]),
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), AGENT_PATH, Some(&caller("proxy_admin"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: AgentJson = reply.json();
    assert_eq!(body["spend"], json("2.5"));
    assert_eq!(
        world.steps(),
        vec![
            String::from("row:agent-1"),
            String::from("keys:[\"agent-1\"]"),
        ]
    );
}

#[tokio::test]
async fn lookup_answers_the_database_row_outside_the_registry() {
    let mut world = World::empty();
    world.with_reads(FakeReads {
        database: true,
        rows: BTreeMap::from([(String::from("agent-1"), core_agent("agent-1"))]),
        keys: vec![key_row("agent-1", "hashed-db")],
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), AGENT_PATH, Some(&caller("proxy_admin"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: AgentJson = reply.json();
    assert_eq!(body["agent_id"], json(r#""agent-1""#));
    assert_eq!(body["keys"][0]["token"], json(r#""hashed-db""#));
}

#[tokio::test]
async fn lookup_attaches_keys_in_alias_order_for_an_admin() {
    let mut world = World::empty();
    let registry = FakeRegistry::default()
        .with_agent("agent-1", policy_agent("agent-1"))
        .with_alias("agent-1", "legacy-1");
    world.with_registry(registry);
    world.with_reads(FakeReads {
        database: true,
        keys: vec![
            key_row("legacy-1", "legacy-token"),
            key_row("agent-1", "stable-token"),
        ],
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), AGENT_PATH, Some(&caller("proxy_admin"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: AgentJson = reply.json();
    assert_eq!(
        body["keys"],
        json(
            r#"[{"token":"stable-token","key_alias":"alias-1","key_name":"name-1"},{"token":"legacy-token","key_alias":"alias-1","key_name":"name-1"}]"#
        )
    );
    assert_eq!(
        world.steps(),
        vec![
            String::from("row:agent-1"),
            String::from("keys:[\"agent-1\", \"legacy-1\"]"),
        ]
    );
}

#[tokio::test]
async fn lookup_hides_keys_from_a_granted_non_admin() {
    let mut world = World::empty();
    world.grant(true);
    world.with_registry(FakeRegistry::default().with_agent("agent-1", policy_agent("agent-1")));
    world.with_reads(FakeReads {
        database: true,
        keys: vec![key_row("agent-1", "hashed-1")],
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), AGENT_PATH, Some(&caller("internal_user"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: AgentJson = reply.json();
    assert_eq!(body["keys"], json("null"));
    assert_eq!(
        world.steps(),
        vec![
            String::from("allowed"),
            String::from("row:agent-1"),
            String::from("keys:[\"agent-1\"]"),
        ]
    );
}

#[tokio::test]
async fn lookup_strips_the_managed_fields_from_an_admin_viewer() {
    let mut world = World::empty();
    let source: PolicyAgent = serde_json::from_str(
        r#"{"agent_id":"agent-1","agent_name":"agent-1","agent_card_params":{},"static_headers":{"x-static":"on"},"extra_headers":["x-one"]}"#,
    )
    .unwrap();
    world.with_registry(FakeRegistry::default().with_agent("agent-1", source));
    world.with_reads(FakeReads {
        database: true,
        ..FakeReads::over(&world.trace)
    });
    let reply = get(
        world.state(),
        AGENT_PATH,
        Some(&caller("proxy_admin_viewer")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: AgentJson = reply.json();
    assert_eq!(body["static_headers"], json("null"));
    assert_eq!(body["extra_headers"], json("null"));
}

#[tokio::test]
async fn lookup_masks_the_params_secrets_even_for_an_admin() {
    let mut world = World::empty();
    let source: PolicyAgent = serde_json::from_str(
        r#"{"agent_id":"agent-1","agent_name":"agent-1","agent_card_params":{},"litellm_params":{"api_key":"sk-live"}}"#,
    )
    .unwrap();
    world.with_registry(FakeRegistry::default().with_agent("agent-1", source));
    world.with_reads(FakeReads {
        database: true,
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), AGENT_PATH, Some(&caller("proxy_admin"))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: AgentJson = reply.json();
    assert_eq!(
        body["litellm_params"]["api_key"],
        AgentJson::String(String::from(REDACTED_BY_LITELM))
    );
}

#[tokio::test]
async fn lookup_answers_a_row_read_failure_as_a_plain_500() {
    let mut world = World::empty();
    world.with_reads(FakeReads {
        database: true,
        row_failure: Some(String::from("row store down")),
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), AGENT_PATH, Some(&caller("proxy_admin"))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail_text(&reply), "row store down");
    assert_eq!(world.steps(), vec![String::from("row:agent-1")]);
}

#[tokio::test]
async fn lookup_answers_a_key_read_failure_as_a_plain_500() {
    let mut world = World::empty();
    world.with_registry(FakeRegistry::default().with_agent("agent-1", policy_agent("agent-1")));
    world.with_reads(FakeReads {
        database: true,
        key_failure: Some(String::from("key store down")),
        ..FakeReads::over(&world.trace)
    });
    let reply = get(world.state(), AGENT_PATH, Some(&caller("proxy_admin"))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail_text(&reply), "key store down");
    assert_eq!(
        world.steps(),
        vec![
            String::from("row:agent-1"),
            String::from("keys:[\"agent-1\"]"),
        ]
    );
}
