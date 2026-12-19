#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::agents::{AgentConfig, AgentResponse, PatchAgentRequest};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::management_rbac::FeatureName;
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

use crate::agent_credentials::response::JwtAgentSettings;
use crate::agent_endpoints::agent_reads::features::{AgentFeatureError, AgentFeatureGate};
use crate::agent_endpoints::agent_reads::{AgentKeyRow, AgentReadError, AgentReads, AgentSpendRow};
use crate::agent_endpoints::agent_writes::registry::{AgentWriteRegistry, AgentWriteRegistryError};
use crate::agent_endpoints::agent_writes::state::AgentWriteState;
use crate::agent_endpoints::agent_writes::{AgentWriteStore, ProxyUrls, agent_write_routes};
use crate::agent_endpoints::identity_admin::issuers::IdentitySettings;
use crate::agent_persistence::error::AgentPersistenceError;

pub(crate) const PROXY_BASE: &str = "http://proxy.test:4000";
pub(crate) const HOST_HEADER: &str = "proxy.test:4000";

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn core_agent(agent_id: &str, agent_name: &str) -> AgentResponse {
    let text = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"{agent_name}","agent_card_params":{{}}}}"#
    );
    serde_json::from_str(&text).unwrap()
}

fn policy_agent() -> PolicyAgent {
    serde_json::from_str(r#"{"agent_id":"taken","agent_name":"taken","agent_card_params":{}}"#)
        .unwrap()
}

pub(crate) fn key(role: &str, user_id: Option<&str>) -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert(String::from("user_role"), JsonData::String(role.to_owned()));
    if let Some(id) = user_id {
        fields.insert(String::from("user_id"), JsonData::String(id.to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(crate) fn caller(role: &str, user_id: Option<&str>) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: String::from("agent-writer"),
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
            source_key: SourceKey(Some(key(role, user_id))),
        },
    }
}

#[derive(Clone, Copy)]
pub(crate) enum StoreFailure {
    Conflict,
    Database,
}

impl StoreFailure {
    fn error(self) -> AgentPersistenceError {
        match self {
            Self::Conflict => AgentPersistenceError::Conflict("Agent name or Entra application"),
            Self::Database => AgentPersistenceError::Database(DbError::NoDbConnected),
        }
    }
}

pub(crate) struct AddedAgent {
    pub(crate) agent: AgentConfig,
    pub(crate) created_by: String,
    pub(crate) agent_id: Option<String>,
}

pub(crate) struct UpdatedAgent {
    pub(crate) agent_id: String,
    pub(crate) agent: AgentConfig,
    pub(crate) updated_by: String,
}

pub(crate) struct PatchedAgent {
    pub(crate) agent_id: String,
    pub(crate) agent: PatchAgentRequest,
    pub(crate) updated_by: String,
}

#[derive(Default)]
pub(crate) struct StoreRecords {
    pub(crate) added: Vec<AddedAgent>,
    pub(crate) updated: Vec<UpdatedAgent>,
    pub(crate) patched: Vec<PatchedAgent>,
    pub(crate) deleted: Vec<String>,
}

#[derive(Clone, Copy)]
enum FakeCall<'call> {
    Add {
        agent: &'call AgentConfig,
        created_by: &'call str,
        agent_id: Option<&'call str>,
    },
    Update {
        agent_id: &'call str,
        agent: &'call AgentConfig,
        updated_by: &'call str,
    },
    Patch {
        agent_id: &'call str,
        agent: &'call PatchAgentRequest,
        updated_by: &'call str,
    },
    Delete {
        agent_id: &'call str,
    },
}

pub(crate) struct FakeStore {
    records: Mutex<StoreRecords>,
    result: AgentResponse,
    failure: Option<StoreFailure>,
}

impl FakeStore {
    pub(crate) fn answering(result: AgentResponse) -> Self {
        Self {
            records: Mutex::new(StoreRecords::default()),
            result,
            failure: None,
        }
    }

    pub(crate) fn failing(result: AgentResponse, failure: StoreFailure) -> Self {
        Self {
            records: Mutex::new(StoreRecords::default()),
            result,
            failure: Some(failure),
        }
    }

    pub(crate) fn records(&self) -> MutexGuard<'_, StoreRecords> {
        lock(&self.records)
    }

    fn store_failure(&self) -> Result<(), AgentPersistenceError> {
        self.failure
            .map_or_else(|| Ok(()), |failure| Err(failure.error()))
    }

    // The failure switch, the one record and the answer every store call shares.
    fn recording(&self, call: FakeCall<'_>) -> Result<AgentResponse, AgentPersistenceError> {
        self.store_failure()?;
        let mut records = lock(&self.records);
        match call {
            FakeCall::Add {
                agent,
                created_by,
                agent_id,
            } => records.added.push(AddedAgent {
                agent: agent.clone(),
                created_by: created_by.to_owned(),
                agent_id: agent_id.map(str::to_owned),
            }),
            FakeCall::Update {
                agent_id,
                agent,
                updated_by,
            } => records.updated.push(UpdatedAgent {
                agent_id: agent_id.to_owned(),
                agent: agent.clone(),
                updated_by: updated_by.to_owned(),
            }),
            FakeCall::Patch {
                agent_id,
                agent,
                updated_by,
            } => records.patched.push(PatchedAgent {
                agent_id: agent_id.to_owned(),
                agent: agent.clone(),
                updated_by: updated_by.to_owned(),
            }),
            FakeCall::Delete { agent_id } => records.deleted.push(agent_id.to_owned()),
        }
        drop(records);
        Ok(self.result.clone())
    }
}

impl AgentWriteStore for FakeStore {
    #[rustfmt::skip]
    fn add_agent(&self, agent: &AgentConfig, created_by: &str, agent_id: Option<&str>) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send {
        ready(self.recording(FakeCall::Add { agent, created_by, agent_id }))
    }

    #[rustfmt::skip]
    fn update_agent(&self, agent_id: &str, agent: &AgentConfig, updated_by: &str) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send {
        ready(self.recording(FakeCall::Update { agent_id, agent, updated_by }))
    }

    #[rustfmt::skip]
    fn patch_agent(&self, agent_id: &str, agent: &PatchAgentRequest, updated_by: &str) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send {
        ready(self.recording(FakeCall::Patch { agent_id, agent, updated_by }))
    }

    #[rustfmt::skip]
    fn delete_agent(&self, agent_id: &str) -> impl Future<Output = Result<(), AgentPersistenceError>> + Send {
        let outcome = match self.recording(FakeCall::Delete { agent_id }) {
            Ok(_stored) => Ok(()),
            Err(error) => Err(error),
        };
        ready(outcome)
    }
}

pub(crate) struct FakeReads {
    pub(crate) database: bool,
    pub(crate) existing: Option<AgentResponse>,
    pub(crate) row_failure: Option<String>,
    pub(crate) looked_up: Mutex<Vec<String>>,
}

impl FakeReads {
    pub(crate) fn over(existing: Option<AgentResponse>) -> Self {
        Self {
            database: true,
            existing,
            row_failure: None,
            looked_up: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn without_database() -> Self {
        let mut reads = Self::over(None);
        reads.database = false;
        reads
    }

    pub(crate) fn failing_row(detail: &str) -> Self {
        let mut reads = Self::over(None);
        reads.row_failure = Some(detail.to_owned());
        reads
    }
}

#[async_trait]
impl AgentReads for FakeReads {
    fn has_database(&self) -> bool {
        self.database
    }

    async fn spend_rows(
        &self,
        _agent_ids: &[String],
    ) -> Result<Vec<AgentSpendRow>, AgentReadError> {
        Ok(Vec::new())
    }

    async fn key_rows(&self, _agent_ids: &[String]) -> Result<Vec<AgentKeyRow>, AgentReadError> {
        Ok(Vec::new())
    }

    async fn agent_row(&self, agent_id: &str) -> Result<Option<AgentResponse>, AgentReadError> {
        lock(&self.looked_up).push(agent_id.to_owned());
        if let Some(detail) = self.row_failure.as_ref() {
            return Err(AgentReadError::Database {
                detail: detail.clone(),
            });
        }
        Ok(self.existing.clone())
    }
}

pub(crate) struct FakeUrls {
    pub(crate) seen: Mutex<Vec<(String, String)>>,
}

impl FakeUrls {
    pub(crate) fn new() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn calls(&self) -> MutexGuard<'_, Vec<(String, String)>> {
        lock(&self.seen)
    }
}

impl ProxyUrls for FakeUrls {
    fn custom_url(&self, request_base_url: &str, request_root_path: &str) -> String {
        lock(&self.seen).push((request_base_url.to_owned(), request_root_path.to_owned()));
        String::from(PROXY_BASE)
    }
}

pub(crate) struct FakeRegistry {
    pub(crate) taken_name: Option<String>,
    pub(crate) register_failure: bool,
    pub(crate) lookups: Mutex<Vec<String>>,
    pub(crate) registered: Mutex<Vec<AgentResponse>>,
    pub(crate) deregistered: Mutex<Vec<String>>,
}

impl FakeRegistry {
    pub(crate) fn empty() -> Self {
        Self {
            taken_name: None,
            register_failure: false,
            lookups: Mutex::new(Vec::new()),
            registered: Mutex::new(Vec::new()),
            deregistered: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn holding(name: &str) -> Self {
        let mut registry = Self::empty();
        registry.taken_name = Some(name.to_owned());
        registry
    }
}

impl AgentWriteRegistry for FakeRegistry {
    fn get_agent_by_name(&self, agent_name: &str) -> Option<PolicyAgent> {
        lock(&self.lookups).push(agent_name.to_owned());
        self.taken_name.as_ref().map(|_name| policy_agent())
    }

    fn register_agent(&self, agent: &AgentResponse) -> Result<(), AgentWriteRegistryError> {
        if self.register_failure {
            return Err(AgentWriteRegistryError::Shape);
        }
        lock(&self.registered).push(agent.clone());
        Ok(())
    }

    fn deregister_agent(&self, agent_name: &str) {
        lock(&self.deregistered).push(agent_name.to_owned());
    }
}

pub(crate) struct FakeFeature {
    pub(crate) denial: bool,
}

#[async_trait]
impl AgentFeatureGate for FakeFeature {
    async fn check(&self, _principal: &Principal) -> Result<(), AgentFeatureError> {
        if self.denial {
            return Err(AgentFeatureError::Denied(Box::new(FeatureName::Agents)));
        }
        Ok(())
    }
}

pub(crate) type TestState =
    AgentWriteState<FakeStore, FakeReads, FakeUrls, FakeRegistry, FakeFeature>;

pub(crate) fn state(
    store: Arc<FakeStore>,
    reads: Arc<FakeReads>,
    urls: Arc<FakeUrls>,
    registry: Arc<FakeRegistry>,
    features: FakeFeature,
) -> TestState {
    AgentWriteState {
        store,
        reads,
        urls,
        registry,
        features: Arc::new(features),
        identity: IdentitySettings::default(),
        jwt: JwtAgentSettings {
            enabled: false,
            agent_id_field_set: false,
        },
        masker: Arc::new(SensitiveDataMasker::default()),
    }
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

impl Reply {
    pub(crate) fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).unwrap()
    }
}

pub(crate) async fn send(
    state: TestState,
    method: &str,
    uri: &str,
    body: Option<&str>,
    caller: Option<&AuthContext>,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, HOST_HEADER);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let payload = body.map_or_else(Body::empty, |text| Body::from(text.to_owned()));
    let mut request = builder.body(payload).unwrap();
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    let response = agent_write_routes(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        body: bytes.to_vec(),
    }
}
