#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::types::{
    CredentialError, CredentialType, McpUserCredentialListItem, OAuthCredentialPayload,
    StoreOAuthCredential,
};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::resolution::{
    DbLookup, LookupFuture, ResolveError, ServerAccessCheck,
};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_models::decisions::Json as JsonValue;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;
use tower::ServiceExt as _;
use tracing::subscriber::{DefaultGuard, set_default};

use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::ports::{
    ByokCredentialInvalidation, OAuthTokenCache, ServerBatchRead, UserCredentialStore,
};
use crate::mcp_user_credential_routes::router::{
    OAUTH_CREDENTIAL_PATH, OAUTH_STATUS_PATH, SERVER_CREDENTIALS_PATH, USER_CREDENTIAL_PATH,
    USER_CREDENTIALS_PATH, routes,
};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_guardrails::failure_hook::ports::Clock;

use super::fakes::{FakeByok, FakeTokens};

type StoreResult<T> = Result<T, CredentialError>;

pub(crate) const BYOK_SERVER: &str = r#"{"server_id":"srv-byok","server_name":"Byok Server","alias":"byok","transport":"http","is_byok":true}"#;
pub(crate) const PLAIN_SERVER: &str =
    r#"{"server_id":"srv-plain","server_name":"Plain Server","alias":"plain","transport":"http"}"#;
pub(crate) const OTHER_SERVER: &str =
    r#"{"server_id":"srv-other","server_name":"Other Server","transport":"http"}"#;
pub(crate) const REGISTRY_SERVER: &str = r#"{"server_id":"srv-reg","name":"Reg","server_name":"Registry Server","alias":"reg-alias","transport":"http"}"#;
pub(crate) const ENFORCED_BINDING: &str = r#"{"server_id":"srv-plain","name":"Enforced","transport":"http","auth_type":"oauth2","oauth_identity_binding":{"mode":"enforce","issuer":"https://idp.example","audiences":["aud"]}}"#;
pub(crate) const AUDIT_BINDING: &str = r#"{"server_id":"srv-plain","name":"Audited","transport":"http","auth_type":"oauth2","oauth_identity_binding":{"mode":"audit","issuer":"https://idp.example","audiences":["aud"]}}"#;

pub(crate) const MEMBER: &str = r#"{"user_id":"user-1"}"#;
pub(crate) const OTHER_MEMBER: &str = r#"{"user_id":"user-2"}"#;
pub(crate) const ADMIN: &str = r#"{"user_id":"admin-1","user_role":"proxy_admin"}"#;
pub(crate) const VIEW_ONLY: &str = r#"{"user_id":"viewer-1","user_role":"proxy_admin_viewer"}"#;
pub(crate) const NO_USER: &str = r#"{"user_role":"proxy_admin"}"#;

pub(crate) fn now() -> DateTime<FixedOffset> {
    at_time("2026-06-01T12:00:00+00:00")
}

pub(crate) fn at_time(raw: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(raw).unwrap()
}

// axum names the server path parameter in braces, so the tests swap it for a concrete id
const SERVER_ID_PARAM: &str = "{server_id}";

pub(crate) fn byok_uri(server_id: &str) -> String {
    USER_CREDENTIAL_PATH.replace(SERVER_ID_PARAM, server_id)
}

pub(crate) fn oauth_uri(server_id: &str) -> String {
    OAUTH_CREDENTIAL_PATH.replace(SERVER_ID_PARAM, server_id)
}

pub(crate) fn status_uri(server_id: &str) -> String {
    OAUTH_STATUS_PATH.replace(SERVER_ID_PARAM, server_id)
}

pub(crate) fn user_list_uri() -> String {
    String::from(USER_CREDENTIALS_PATH)
}

pub(crate) fn server_list_uri(server_id: &str) -> String {
    SERVER_CREDENTIALS_PATH.replace(SERVER_ID_PARAM, server_id)
}

fn key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap()
}

pub(crate) fn context(fields: &str) -> AuthContext {
    let raw = r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#;
    let mut principal: Principal = serde_json::from_str(raw).unwrap();
    principal.source_key = SourceKey(Some(key(fields)));
    AuthContext { principal }
}

#[derive(Clone, Default)]
pub(crate) struct Journal(Arc<Mutex<Vec<String>>>);

impl Journal {
    pub(crate) fn record(&self, event: String) {
        self.0.lock().unwrap().push(event);
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn count(&self, prefix: &str) -> usize {
        self.entries()
            .iter()
            .filter(|event| event.starts_with(prefix))
            .count()
    }
}

enum Row {
    Byok,
    OAuth(OAuthCredentialPayload),
}

#[derive(Clone)]
pub(crate) struct OAuthRequest {
    pub(crate) user_id: String,
    pub(crate) server_id: String,
    pub(crate) access_token: SecretString,
    pub(crate) refresh_token: Option<SecretString>,
    pub(crate) expires_in: Option<i64>,
    pub(crate) scopes: Option<Vec<String>>,
    pub(crate) skip_byok_guard: bool,
    pub(crate) identity_binding_proof: Option<String>,
}

pub(crate) struct FakeStore {
    journal: Journal,
    rows: Mutex<BTreeMap<(String, String), Row>>,
    orphans: Mutex<Vec<OAuthCredentialPayload>>,
    oauth_requests: Mutex<Vec<OAuthRequest>>,
    fail_store: AtomicBool,
    fail_read: AtomicBool,
    fail_delete: AtomicBool,
    fail_list: AtomicBool,
}

impl FakeStore {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            rows: Mutex::new(BTreeMap::new()),
            orphans: Mutex::new(Vec::new()),
            oauth_requests: Mutex::new(Vec::new()),
            fail_store: AtomicBool::new(false),
            fail_read: AtomicBool::new(false),
            fail_delete: AtomicBool::new(false),
            fail_list: AtomicBool::new(false),
        }
    }

    pub(crate) fn seed_byok(&self, user_id: &str, server_id: &str) {
        self.rows
            .lock()
            .unwrap()
            .insert((user_id.to_owned(), server_id.to_owned()), Row::Byok);
    }

    pub(crate) fn seed_oauth(
        &self,
        user_id: &str,
        server_id: &str,
        expires_at: Option<&str>,
        connected_at: Option<&str>,
    ) {
        let payload = OAuthCredentialPayload {
            access_token: Some(SecretString::from("seeded-access-token")),
            credential_type: CredentialType::Oauth2,
            refresh_token: None,
            expires_at: expires_at.map(str::to_owned),
            connected_at: connected_at.map(str::to_owned),
            scopes: None,
            identity_binding_proof: None,
            server_id: None,
        };
        self.rows.lock().unwrap().insert(
            (user_id.to_owned(), server_id.to_owned()),
            Row::OAuth(payload),
        );
    }

    pub(crate) fn seed_orphan(&self, expires_at: Option<&str>) {
        let payload = OAuthCredentialPayload {
            access_token: Some(SecretString::from("orphan-access-token")),
            credential_type: CredentialType::Oauth2,
            refresh_token: None,
            expires_at: expires_at.map(str::to_owned),
            connected_at: None,
            scopes: None,
            identity_binding_proof: None,
            server_id: None,
        };
        self.orphans.lock().unwrap().push(payload);
    }

    pub(crate) fn has_row(&self, user_id: &str, server_id: &str) -> bool {
        self.rows
            .lock()
            .unwrap()
            .contains_key(&(user_id.to_owned(), server_id.to_owned()))
    }

    pub(crate) fn oauth_requests(&self) -> Vec<OAuthRequest> {
        self.oauth_requests.lock().unwrap().clone()
    }

    pub(crate) fn fail_store(&self) {
        self.fail_store.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_reads(&self) {
        self.fail_read.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_deletes(&self) {
        self.fail_delete.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_lists(&self) {
        self.fail_list.store(true, Ordering::SeqCst);
    }

    fn begin(&self, event: String, fail: &AtomicBool) -> StoreResult<()> {
        self.journal.record(event);
        if fail.load(Ordering::SeqCst) {
            return Err(CredentialError::MissingField { field: "test" });
        }
        Ok(())
    }

    fn begin_delete(&self, user_id: &str, server_id: &str) -> StoreResult<()> {
        self.begin(format!("delete:{user_id}:{server_id}"), &self.fail_delete)
    }
}

#[async_trait]
impl UserCredentialStore for FakeStore {
    async fn store_byok(
        &self,
        user_id: &str,
        server_id: &str,
        _credential: &SecretString,
    ) -> StoreResult<()> {
        self.begin(
            format!("store_byok:{user_id}:{server_id}"),
            &self.fail_store,
        )?;
        self.rows
            .lock()
            .unwrap()
            .insert((user_id.to_owned(), server_id.to_owned()), Row::Byok);
        Ok(())
    }

    async fn store_oauth(&self, request: &StoreOAuthCredential<'_>) -> StoreResult<()> {
        self.begin(
            format!("store_oauth:{}:{}", request.user_id, request.server_id),
            &self.fail_store,
        )?;
        self.oauth_requests.lock().unwrap().push(OAuthRequest {
            user_id: request.user_id.to_owned(),
            server_id: request.server_id.to_owned(),
            access_token: request.access_token.clone(),
            refresh_token: request.refresh_token.cloned(),
            expires_in: request.expires_in,
            scopes: request.scopes.map(<[String]>::to_vec),
            skip_byok_guard: request.skip_byok_guard,
            identity_binding_proof: request.identity_binding_proof.map(str::to_owned),
        });
        let key = (request.user_id.to_owned(), request.server_id.to_owned());
        let mut rows = self.rows.lock().unwrap();
        if matches!(rows.get(&key), Some(Row::Byok)) && !request.skip_byok_guard {
            return Err(CredentialError::RefusesByokOverwrite {
                user_id: request.user_id.to_owned(),
                server_id: request.server_id.to_owned(),
            });
        }
        let payload = OAuthCredentialPayload {
            access_token: Some(request.access_token.clone()),
            credential_type: CredentialType::Oauth2,
            refresh_token: request.refresh_token.cloned(),
            expires_at: request
                .expires_in
                .map(|seconds| format!("stored+{seconds}s")),
            connected_at: Some(String::from("stored-connected")),
            scopes: request.scopes.map(<[String]>::to_vec),
            identity_binding_proof: request.identity_binding_proof.map(str::to_owned),
            server_id: None,
        };
        rows.insert(key, Row::OAuth(payload));
        drop(rows);
        Ok(())
    }

    async fn get_oauth(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> StoreResult<Option<OAuthCredentialPayload>> {
        self.begin(format!("get_oauth:{user_id}:{server_id}"), &self.fail_read)?;
        let rows = self.rows.lock().unwrap();
        let found = match rows.get(&(user_id.to_owned(), server_id.to_owned())) {
            Some(Row::OAuth(payload)) => Some(payload.clone()),
            Some(Row::Byok) | None => None,
        };
        drop(rows);
        Ok(found)
    }

    async fn delete(&self, user_id: &str, server_id: &str) -> StoreResult<()> {
        self.begin_delete(user_id, server_id)?;
        let key = (user_id.to_owned(), server_id.to_owned());
        self.rows.lock().unwrap().remove(&key);
        Ok(())
    }

    async fn list_user_oauth(&self, user_id: &str) -> StoreResult<Vec<OAuthCredentialPayload>> {
        self.begin(format!("list_user_oauth:{user_id}"), &self.fail_list)?;
        let rows = self.rows.lock().unwrap();
        let mut payloads = Vec::new();
        for ((row_user, row_server), row) in rows.iter() {
            if row_user != user_id {
                continue;
            }
            if let Row::OAuth(payload) = row {
                let mut tagged = payload.clone();
                tagged.server_id = Some(row_server.clone());
                payloads.push(tagged);
            }
        }
        drop(rows);
        payloads.extend(self.orphans.lock().unwrap().clone());
        Ok(payloads)
    }

    async fn list_server_credentials(
        &self,
        server_id: &str,
    ) -> StoreResult<Vec<McpUserCredentialListItem>> {
        self.begin(format!("list_server:{server_id}"), &self.fail_list)?;
        let rows = self.rows.lock().unwrap();
        let mut items = Vec::new();
        for ((user_id, row_server), row) in rows.iter() {
            if row_server != server_id {
                continue;
            }
            let (credential_type, expires_at, connected_at) = match row {
                Row::Byok => (CredentialType::Byok, None, None),
                Row::OAuth(payload) => (
                    CredentialType::Oauth2,
                    payload.expires_at.clone(),
                    payload.connected_at.clone(),
                ),
            };
            items.push(McpUserCredentialListItem {
                user_id: user_id.clone(),
                credential_type,
                expires_at,
                connected_at,
                updated_at: String::from("2026-01-01T00:00:00+00:00"),
            });
        }
        drop(rows);
        Ok(items)
    }
}

pub(crate) struct FakeServers {
    journal: Journal,
    rows: BTreeMap<String, &'static str>,
    fail: AtomicBool,
}

#[async_trait]
impl ServerBatchRead for FakeServers {
    async fn get_mcp_servers(
        &self,
        server_ids: &[String],
    ) -> Result<Vec<McpServerTable>, McpTableError> {
        self.journal
            .record(format!("servers:{}", server_ids.join(",")));
        if self.fail.load(Ordering::SeqCst) {
            return Err(McpTableError::ServerNotFound {
                server_id: String::from("batch"),
            });
        }
        let rows = server_ids
            .iter()
            .filter_map(|server_id| self.rows.get(server_id))
            .map(|json| serde_json::from_str(json).unwrap())
            .collect();
        Ok(rows)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum LookupAnswer {
    Found(&'static str),
    Missing,
    Fails,
}

pub(crate) struct FakeDb {
    journal: Journal,
    answer: LookupAnswer,
}

impl DbLookup for FakeDb {
    fn db_table<'lookup>(
        &'lookup self,
        server_id: &'lookup str,
    ) -> LookupFuture<'lookup, Option<McpServerTable>> {
        self.journal.record(format!("lookup:{server_id}"));
        let result = match self.answer {
            LookupAnswer::Found(json) => Ok(Some(serde_json::from_str(json).unwrap())),
            LookupAnswer::Missing => Ok(None),
            LookupAnswer::Fails => Err(ResolveError::from(McpTableError::ServerNotFound {
                server_id: server_id.to_owned(),
            })),
        };
        Box::pin(ready(result))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the access check failed")]
pub(crate) struct AccessFailure;

#[derive(Clone, Copy)]
pub(crate) enum AccessAnswer {
    Allows,
    Denies,
    Fails,
}

pub(crate) struct FakeAccess {
    journal: Journal,
    answer: AccessAnswer,
}

impl ServerAccessCheck for FakeAccess {
    type Error = AccessFailure;

    fn can_access(
        &self,
        _auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        self.journal.record(format!("access:{server_id}"));
        let result = match self.answer {
            AccessAnswer::Allows => Ok(true),
            AccessAnswer::Denies => Ok(false),
            AccessAnswer::Fails => Err(AccessFailure),
        };
        ready(result)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("source failure {number}")]
pub(crate) struct SourceFailure {
    number: u8,
}

#[derive(Clone)]
pub(crate) enum SourcesAnswer {
    Nothing,
    Ids(Vec<Vec<&'static str>>),
    Fails,
}

pub(crate) struct FakeSources {
    journal: Journal,
    answer: SourcesAnswer,
    calls: Mutex<usize>,
}

impl FakeSources {
    fn contexts_for(&self, auth: &UserAPIKeyAuth) -> Vec<UserAPIKeyAuth> {
        match &self.answer {
            SourcesAnswer::Ids(lists) => vec![auth.clone(); lists.len()],
            SourcesAnswer::Nothing => Vec::new(),
            SourcesAnswer::Fails => vec![auth.clone()],
        }
    }

    fn allowed_for(&self) -> Result<Vec<String>, SourceFailure> {
        match &self.answer {
            SourcesAnswer::Fails => Err(SourceFailure { number: 1 }),
            SourcesAnswer::Nothing => Ok(Vec::new()),
            SourcesAnswer::Ids(lists) => {
                let mut calls = self
                    .calls
                    .lock()
                    .map_err(|_poisoned| SourceFailure { number: 2 })?;
                let index = *calls;
                *calls = calls.saturating_add(1);
                drop(calls);
                let ids = lists.get(index).cloned().unwrap_or_default();
                Ok(ids.into_iter().map(String::from).collect())
            }
        }
    }
}

impl AccessibleServerSources for FakeSources {
    type Error = SourceFailure;

    fn effective_auth_contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, Self::Error>> + Send {
        self.journal.record("sources:contexts".to_owned());
        ready(Ok(self.contexts_for(auth)))
    }

    fn allowed_server_tables(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<McpServerTable>, Self::Error>> + Send {
        self.journal.record("sources:allowed".to_owned());
        ready(self.allowed_for().map(|ids| {
            ids.into_iter()
                .map(|server_id| table_for(&server_id))
                .collect()
        }))
    }
}

fn table_for(server_id: &str) -> McpServerTable {
    serde_json::from_str(&format!(
        r#"{{"server_id":"{server_id}","transport":"http"}}"#
    ))
    .unwrap()
}

pub(crate) struct Harness {
    journal: Journal,
    store: Arc<FakeStore>,
    byok: Arc<FakeByok>,
    tokens: Arc<FakeTokens>,
    batch: Vec<(&'static str, &'static str)>,
    batch_fails: bool,
    database: bool,
    lookup: LookupAnswer,
    access: AccessAnswer,
    sources: SourcesAnswer,
    clock: DateTime<FixedOffset>,
    registry_servers: Vec<&'static str>,
}

impl Harness {
    pub(crate) fn new() -> Self {
        let journal = Journal::default();
        Self {
            journal: journal.clone(),
            store: Arc::new(FakeStore::new(journal.clone())),
            byok: Arc::new(FakeByok {
                journal: journal.clone(),
            }),
            tokens: Arc::new(FakeTokens { journal }),
            batch: Vec::new(),
            batch_fails: false,
            database: true,
            lookup: LookupAnswer::Found(BYOK_SERVER),
            access: AccessAnswer::Allows,
            sources: SourcesAnswer::Nothing,
            clock: now(),
            registry_servers: Vec::new(),
        }
    }

    pub(crate) fn without_database(mut self) -> Self {
        self.database = false;
        self
    }

    pub(crate) fn for_server(mut self, json: &'static str) -> Self {
        self.lookup = LookupAnswer::Found(json);
        self
    }

    pub(crate) fn unknown_server(mut self) -> Self {
        self.lookup = LookupAnswer::Missing;
        self
    }

    pub(crate) fn failing_lookup(mut self) -> Self {
        self.lookup = LookupAnswer::Fails;
        self
    }

    pub(crate) fn denying_access(mut self) -> Self {
        self.access = AccessAnswer::Denies;
        self
    }

    pub(crate) fn failing_access(mut self) -> Self {
        self.access = AccessAnswer::Fails;
        self
    }

    pub(crate) fn answering_from(mut self, sources: SourcesAnswer) -> Self {
        self.sources = sources;
        self
    }

    pub(crate) fn at(mut self, clock: DateTime<FixedOffset>) -> Self {
        self.clock = clock;
        self
    }

    pub(crate) fn with_registry_servers(mut self, servers: Vec<&'static str>) -> Self {
        self.registry_servers = servers;
        self
    }

    pub(crate) fn with_batch(mut self, rows: Vec<(&'static str, &'static str)>) -> Self {
        self.batch = rows;
        self
    }

    pub(crate) fn failing_batch(mut self) -> Self {
        self.batch_fails = true;
        self
    }

    pub(crate) fn store(&self) -> &FakeStore {
        &self.store
    }

    pub(crate) fn journal(&self) -> Vec<String> {
        self.journal.entries()
    }

    pub(crate) fn events_starting(&self, prefix: &str) -> usize {
        self.journal.count(prefix)
    }

    fn registry(&self) -> SharedRegistry {
        let settings = RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: true,
            internal_ip_ranges: None,
        };
        let config_servers = self
            .registry_servers
            .iter()
            .map(|json| serde_json::from_str(json).unwrap())
            .collect();
        Arc::new(RwLock::new(ServerRegistry::new(
            settings,
            config_servers,
            Vec::new(),
        )))
    }

    fn db_port(&self) -> Arc<dyn DbLookup> {
        let db = FakeDb {
            journal: self.journal.clone(),
            answer: self.lookup,
        };
        Arc::new(db)
    }

    fn access_port(&self) -> Arc<FakeAccess> {
        Arc::new(FakeAccess {
            journal: self.journal.clone(),
            answer: self.access,
        })
    }

    fn sources_port(&self) -> Arc<FakeSources> {
        Arc::new(FakeSources {
            journal: self.journal.clone(),
            answer: self.sources.clone(),
            calls: Mutex::new(0),
        })
    }

    pub(crate) fn router(&self) -> Router {
        let store: Arc<dyn UserCredentialStore> = Arc::<FakeStore>::clone(&self.store);
        let byok: Arc<dyn ByokCredentialInvalidation> = Arc::<FakeByok>::clone(&self.byok);
        let tokens: Arc<dyn OAuthTokenCache> = Arc::<FakeTokens>::clone(&self.tokens);
        let servers: Arc<dyn ServerBatchRead> = Arc::new(FakeServers {
            journal: self.journal.clone(),
            rows: self
                .batch
                .iter()
                .map(|(server_id, json)| (String::from(*server_id), *json))
                .collect(),
            fail: AtomicBool::new(self.batch_fails),
        });
        let state = UserCredentialRoutesState {
            database: self
                .database
                .then(|| Arc::new(PostgresStore { pool: None })),
            store,
            byok,
            tokens,
            servers,
            registry: self.registry(),
            db_lookup: self.db_port(),
            access: self.access_port(),
            sources: self.sources_port(),
            clock: Arc::new(FixedClock(self.clock)),
        };
        routes(state)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FixedClock(pub(crate) DateTime<FixedOffset>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.0
    }
}

pub(crate) fn get(uri: &str, caller: Option<&AuthContext>) -> Request<Body> {
    request("GET", uri, caller, None)
}

pub(crate) fn delete(uri: &str, caller: Option<&AuthContext>) -> Request<Body> {
    request("DELETE", uri, caller, None)
}

pub(crate) fn post(uri: &str, caller: Option<&AuthContext>, body: &str) -> Request<Body> {
    post_raw(uri, caller, Some("application/json"), body.as_bytes())
}

pub(crate) fn post_raw(
    uri: &str,
    caller: Option<&AuthContext>,
    content_type: Option<&str>,
    body: &[u8],
) -> Request<Body> {
    request("POST", uri, caller, Some((content_type, body)))
}

fn request(
    method: &str,
    uri: &str,
    caller: Option<&AuthContext>,
    posted: Option<(Option<&str>, &[u8])>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some((Some(content_type), _)) = posted {
        builder = builder.header("content-type", content_type);
    }
    let mut built = builder
        .body(posted.map_or_else(Body::empty, |(_, bytes)| Body::from(bytes.to_vec())))
        .unwrap();
    if let Some(context) = caller {
        built.extensions_mut().insert(context.clone());
    }
    built
}

pub(crate) async fn call(app: Router, request: Request<Body>) -> Reply {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        body: bytes.to_vec(),
    }
}

pub(crate) struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }

    pub(crate) fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).unwrap()
    }

    pub(crate) fn detail(&self) -> BTreeMap<String, String> {
        self.json::<TextMapDetail>().detail
    }

    pub(crate) fn issues(&self) -> Vec<TestIssue> {
        self.json::<IssuesDetail>().detail
    }

    pub(crate) fn error(&self) -> ErrorPayload {
        self.json::<ErrorEnvelope>().error
    }

    pub(crate) fn object(&self) -> IndexMap<String, JsonValue> {
        let JsonValue::Object(fields) = self.json::<JsonValue>() else {
            panic!("the body is not a JSON object");
        };
        fields
    }

    pub(crate) fn objects(&self) -> Vec<IndexMap<String, JsonValue>> {
        let items = match self.json::<JsonValue>() {
            JsonValue::List(items) => items,
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Text(_)
            | JsonValue::Object(_) => panic!("the body is not a JSON array"),
        };
        let mut objects = Vec::new();
        for item in items {
            match item {
                JsonValue::Object(fields) => objects.push(fields),
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::Text(_)
                | JsonValue::List(_) => panic!("a list item is not a JSON object"),
            }
        }
        objects
    }

    pub(crate) fn text_at(&self, key: &str) -> String {
        field_text(&self.object(), key)
    }

    pub(crate) fn bool_at(&self, key: &str) -> bool {
        field_bool(&self.object(), key)
    }

    pub(crate) fn null_at(&self, key: &str) -> bool {
        field_is_null(&self.object(), key)
    }
}

pub(crate) fn field_text(object: &IndexMap<String, JsonValue>, key: &str) -> String {
    match object.get(key) {
        Some(JsonValue::Text(value)) => value.clone(),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::List(_)
            | JsonValue::Object(_),
        )
        | None => panic!("the field {key} is not a text"),
    }
}

pub(crate) fn field_bool(object: &IndexMap<String, JsonValue>, key: &str) -> bool {
    let Some(value) = object.get(key) else {
        panic!("the field {key} is not a boolean");
    };
    if let JsonValue::Bool(flag) = value {
        return *flag;
    }
    panic!("the field {key} is not a boolean");
}

pub(crate) fn field_is_null(object: &IndexMap<String, JsonValue>, key: &str) -> bool {
    matches!(object.get(key), Some(JsonValue::Null))
}

#[derive(Deserialize)]
struct TextMapDetail {
    detail: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct IssuesDetail {
    detail: Vec<TestIssue>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct TestIssue {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) loc: Vec<String>,
    pub(crate) msg: String,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorPayload,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ErrorPayload {
    pub(crate) message: String,
    #[serde(rename = "type")]
    pub(crate) kind: String,
}

#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn capture() -> (Captured, DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .finish();
    (captured, set_default(subscriber))
}

pub(crate) fn secret_text(value: &SecretString) -> String {
    value.expose_secret().to_owned()
}
