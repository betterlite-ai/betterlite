use std::collections::VecDeque;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::{HeaderMap, StatusCode, Uri};
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp_stored_contracts::{JsonValue, MCPCredentials};
use betterlite_mcp::dcr_hydration::PersistedDcrCredentials;
use betterlite_mcp::redirect_trust::RedirectAllowlists;
use betterlite_mcp::server_build::Decryptor;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Duration, FixedOffset, TimeZone as _, Utc};
use tokio::task::yield_now;

use crate::mcp::dcr_flows::mint::MintState;
use crate::mcp::dcr_flows::{
    ClientStore, CredentialSource, DcrFlows, DcrUpdate, DcrUpdateOutcome, DiscoveryJoin,
    FaultRenderer, ServerRow, StoreFailure, TokenFaultOutcome, TransportFailure, UpstreamHttp,
    UpstreamReply,
};
use crate::mcp::oauth_routes::ports::{FlowBody, FlowError, FlowReply, RegisterArgs, RequestParts};
use betterlite_server_guardrails::failure_hook::ports::Clock;

pub(crate) const PROXY_BASE: &str = "https://proxy.example.test";
pub(crate) const SERVER: &str = "test-oauth-1";
pub(crate) const CALLBACK: &str = "https://proxy.example.test/callback";

pub(crate) type Fixture = DcrFlows<FakeJoin, FakeHttp, FakeFaults, FakeStore, FakeDecryptor>;

#[derive(Clone, Default)]
pub(crate) struct Calls {
    entries: Arc<Mutex<Vec<String>>>,
}

impl Calls {
    pub(crate) fn entries(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn push(&self, call: String) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

pub(crate) fn fixed_now() -> DateTime<FixedOffset> {
    Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
        .single()
        .expect("the fixed instant exists")
        .fixed_offset()
}

#[derive(Clone)]
pub(crate) struct FakeClock {
    now: Arc<Mutex<DateTime<FixedOffset>>>,
}

impl FakeClock {
    pub(crate) fn new(now: DateTime<FixedOffset>) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
        }
    }

    pub(crate) fn advance(&self, seconds: i64) {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        *now = now
            .checked_add_signed(Duration::seconds(seconds))
            .expect("the test instant stays in range");
    }
}

impl Clock for FakeClock {
    fn now(&self) -> DateTime<FixedOffset> {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) fn fixture() -> Fixture {
    DcrFlows {
        join: FakeJoin::default(),
        http: FakeHttp::default(),
        faults: FakeFaults::default(),
        store: FakeStore::default(),
        decryptor: FakeDecryptor::default(),
        redirect_allowlists: Arc::new(RedirectAllowlists::default()),
        clock: Arc::new(FakeClock::new(fixed_now())),
        mint: MintState::default(),
    }
}

pub(crate) fn clocked(clock: &Arc<FakeClock>) -> Fixture {
    let concrete = Arc::clone(clock);
    let shared: Arc<dyn Clock> = concrete;
    let mut flows = fixture();
    flows.clock = shared;
    flows
}

pub(crate) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the literal is JSON")
}

pub(crate) fn request() -> RequestParts {
    let uri = Uri::from_static("/mcp/authorize");
    let headers = HeaderMap::new();
    RequestParts {
        method: "GET".to_owned(),
        uri,
        headers,
        client_ip: None,
    }
}

pub(crate) fn register_args<'flow>(
    request: &'flow RequestParts,
    server: &'flow MCPServer,
) -> RegisterArgs<'flow> {
    RegisterArgs {
        request,
        server,
        client_name: Some("client-app"),
        grant_types: None,
        response_types: None,
        token_endpoint_auth_method: None,
        fallback_client_id: "client-fallback",
        persist_credentials: false,
        client_redirect_uris: None,
    }
}

pub(crate) fn server(server_id: &str, extra: &str) -> MCPServer {
    server_named(server_id, server_id, extra)
}

pub(crate) const REGISTRATION_ROW: &str =
    r#"{"client_id":"row-client","redirect_uris":["https://proxy.example.test/callback"]}"#;

pub(crate) fn current_row() -> ServerRow {
    server_row(SERVER, Some(REGISTRATION_ROW))
}

pub(crate) fn oauth_server(extra: &str) -> MCPServer {
    server(SERVER, &format!(r#","auth_type":"oauth2"{extra}"#))
}

pub(crate) fn server_named(server_id: &str, name: &str, extra: &str) -> MCPServer {
    let encoded = format!(
        r#"{{"server_id":"{server_id}","name":"{name}","transport":"sse","url":"https://mcp.example.test/sse"{extra}}}"#
    );
    serde_json::from_str(&encoded).expect("the synthetic MCP server decodes")
}

pub(crate) fn server_without_url(server_id: &str, extra: &str) -> MCPServer {
    let encoded =
        format!(r#"{{"server_id":"{server_id}","name":"{server_id}","transport":"sse"{extra}}}"#);
    serde_json::from_str(&encoded).expect("the synthetic MCP server decodes")
}

pub(crate) fn upstream(status: u16, body: &str) -> UpstreamReply {
    UpstreamReply {
        status,
        body: body.to_owned(),
        content_type: Some("application/json".to_owned()),
    }
}

pub(crate) fn transport_failure(message: &str) -> TransportFailure {
    TransportFailure {
        message: message.to_owned(),
    }
}

pub(crate) fn store_failure(message: &str) -> StoreFailure {
    StoreFailure {
        message: message.to_owned(),
    }
}

pub(crate) fn persisted_credentials(
    client_id: Option<&str>,
    client_secret: Option<&str>,
    token_endpoint_auth_method: Option<&str>,
    redirect_uris: Option<Vec<&str>>,
) -> PersistedDcrCredentials {
    PersistedDcrCredentials {
        client_id: client_id.map(str::to_owned),
        client_secret: client_secret.map(str::to_owned),
        token_endpoint_auth_method: token_endpoint_auth_method.map(str::to_owned),
        redirect_uris: redirect_uris.map(|uris| uris.into_iter().map(str::to_owned).collect()),
    }
}

pub(crate) fn blob(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the credentials blob decodes")
}

pub(crate) fn server_row(server_id: &str, credentials_blob: Option<&str>) -> ServerRow {
    let row = format!(r#"{{"server_id":"{server_id}","transport":"sse"}}"#);
    ServerRow {
        credentials: credentials_blob.map(blob),
        row: serde_json::from_str::<McpServerTable>(&row).expect("the synthetic row decodes"),
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeDecryptor {
    pub(crate) calls: Calls,
    pub(crate) prefix: String,
}

impl FakeDecryptor {
    pub(crate) fn prefixed(prefix: &str) -> Self {
        Self {
            calls: Calls::default(),
            prefix: prefix.to_owned(),
        }
    }
}

impl Decryptor for FakeDecryptor {
    fn decrypt(&self, value: &str, key: &str) -> String {
        self.calls.push(format!("{key}:{value}"));
        format!("{}{value}", self.prefix)
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeJoin {
    pub(crate) result: Option<MCPServer>,
    pub(crate) failure: Option<FlowError>,
    pub(crate) calls: Calls,
}

impl FakeJoin {
    pub(crate) fn with_result(mut self, result: MCPServer) -> Self {
        self.result = Some(result);
        self
    }

    pub(crate) fn with_failure(mut self, failure: FlowError) -> Self {
        self.failure = Some(failure);
        self
    }
}

impl DiscoveryJoin for FakeJoin {
    fn ensure_endpoints(
        &self,
        server: &MCPServer,
    ) -> impl Future<Output = Result<MCPServer, FlowError>> + Send {
        self.calls.push(format!("join {}", server.fields.server_id));
        if let Some(failure) = &self.failure {
            return ready(Err(failure.clone()));
        }
        ready(Ok(self.result.clone().unwrap_or_else(|| server.clone())))
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeHttp {
    pub(crate) replies: Arc<Mutex<VecDeque<Result<UpstreamReply, TransportFailure>>>>,
    pub(crate) calls: Calls,
    pub(crate) yield_first: bool,
}

impl FakeHttp {
    pub(crate) fn with_reply(self, reply: UpstreamReply) -> Self {
        self.push(Ok(reply));
        self
    }

    pub(crate) fn with_body(self, body: &str) -> Self {
        self.with_reply(upstream(200, body))
    }

    pub(crate) fn with_failure(self, failure: TransportFailure) -> Self {
        self.push(Err(failure));
        self
    }

    pub(crate) fn yielding(mut self) -> Self {
        self.yield_first = true;
        self
    }

    fn push(&self, reply: Result<UpstreamReply, TransportFailure>) {
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(reply);
    }
}

impl UpstreamHttp for FakeHttp {
    fn post_json(
        &self,
        url: &str,
        body: &Json,
    ) -> impl Future<Output = Result<UpstreamReply, TransportFailure>> + Send {
        let call = format!(
            "post {url} {}",
            serde_json::to_string(body).expect("the request body serializes")
        );
        let calls = self.calls.clone();
        let replies = Arc::clone(&self.replies);
        let yield_first = self.yield_first;
        async move {
            calls.push(call);
            if yield_first {
                yield_now().await;
            }
            let reply = replies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front();
            reply.expect("the fake has a reply for this call")
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeFaults {
    pub(crate) status: u16,
    pub(crate) detail: Option<Json>,
    pub(crate) calls: Calls,
    pub(crate) token_invalid_grant: bool,
    pub(crate) token_status: Option<u16>,
    pub(crate) token_detail: Option<Json>,
}

impl FakeFaults {
    pub(crate) fn rejecting(status: u16, detail: Json) -> Self {
        Self {
            status,
            detail: Some(detail),
            calls: Calls::default(),
            token_invalid_grant: false,
            token_status: None,
            token_detail: None,
        }
    }

    pub(crate) fn token_rejecting(mut self, status: u16, detail: Json) -> Self {
        self.token_status = Some(status);
        self.token_detail = Some(detail);
        self
    }

    pub(crate) fn with_invalid_grant(mut self) -> Self {
        self.token_invalid_grant = true;
        self
    }
}

impl FaultRenderer for FakeFaults {
    fn dcr_rejection(&self, reply: &UpstreamReply, log_context: &str) -> (u16, Json) {
        self.calls
            .push(format!("reject {} {log_context}", reply.status));
        (self.status, self.detail.clone().unwrap_or(Json::Null))
    }

    fn token_rejection(
        &self,
        reply: &UpstreamReply,
        source: CredentialSource,
        log_context: &str,
    ) -> TokenFaultOutcome {
        self.calls.push(format!(
            "token_reject {} {source:?} {log_context}",
            reply.status
        ));
        let status = self.token_status.unwrap_or(502);
        let detail = self
            .token_detail
            .clone()
            .unwrap_or_else(|| Json::Text("the upstream rejected the token request".to_owned()));
        TokenFaultOutcome {
            invalid_grant: self.token_invalid_grant,
            reply: FlowReply {
                status: StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                headers: HeaderMap::new(),
                body: FlowBody::Json(detail),
            },
        }
    }

    fn protocol_fault(&self, note: &str) -> FlowReply {
        self.calls.push(format!("protocol_fault {note}"));
        FlowReply {
            status: StatusCode::BAD_GATEWAY,
            headers: HeaderMap::new(),
            body: FlowBody::Json(Json::Text(note.to_owned())),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeStore {
    pub(crate) row: Option<ServerRow>,
    pub(crate) row_replies: Arc<Mutex<VecDeque<Option<ServerRow>>>>,
    pub(crate) row_error: Option<StoreFailure>,
    pub(crate) store_blob: Option<JsonValue>,
    pub(crate) store_error: Option<StoreFailure>,
    pub(crate) config_declared: bool,
    pub(crate) update: Option<DcrUpdateOutcome>,
    pub(crate) update_error: Option<StoreFailure>,
    pub(crate) upsert_error: Option<StoreFailure>,
    pub(crate) refresh_error: Option<StoreFailure>,
    pub(crate) calls: Calls,
    pub(crate) updates: Arc<Mutex<Vec<DcrUpdate>>>,
    pub(crate) upserts: Arc<Mutex<Vec<(String, MCPCredentials)>>>,
    pub(crate) refreshed: Arc<Mutex<Vec<String>>>,
}

impl FakeStore {
    pub(crate) fn with_row(mut self, row: ServerRow) -> Self {
        self.row = Some(row);
        self
    }

    pub(crate) fn with_row_after_first(mut self, row: ServerRow) -> Self {
        self.row = Some(row);
        self.row_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(None);
        self
    }

    pub(crate) fn with_update(mut self, update: DcrUpdateOutcome) -> Self {
        self.update = Some(update);
        self
    }

    pub(crate) fn with_row_error(mut self, error: StoreFailure) -> Self {
        self.row_error = Some(error);
        self
    }

    pub(crate) fn with_update_error(mut self, error: StoreFailure) -> Self {
        self.update_error = Some(error);
        self
    }

    pub(crate) fn config_declared(mut self) -> Self {
        self.config_declared = true;
        self
    }

    pub(crate) fn recorded_updates(&self) -> Vec<DcrUpdate> {
        self.updates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn recorded_upserts(&self) -> Vec<(String, MCPCredentials)> {
        self.upserts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn recorded_refreshes(&self) -> Vec<String> {
        self.refreshed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ClientStore for FakeStore {
    fn server_row(
        &self,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<ServerRow>, StoreFailure>> + Send {
        self.calls.push(format!("row {server_id}"));
        if let Some(error) = &self.row_error {
            return ready(Err(error.clone()));
        }
        let seeded = self
            .row_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        ready(Ok(seeded.unwrap_or_else(|| self.row.clone())))
    }

    fn store_client(
        &self,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<JsonValue>, StoreFailure>> + Send {
        self.calls.push(format!("store_client {server_id}"));
        let blob = self.store_blob.clone();
        let failure = self.store_error.clone();
        ready(failure.map_or(Ok(blob), Err))
    }

    fn update_server_credentials(
        &self,
        data: DcrUpdate,
    ) -> impl Future<Output = Result<DcrUpdateOutcome, StoreFailure>> + Send {
        self.calls.push(format!("update {}", data.server_id));
        self.updates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(data);
        self.update_error.as_ref().map_or_else(
            || {
                ready(Ok(self
                    .update
                    .clone()
                    .unwrap_or(DcrUpdateOutcome::NotFound)))
            },
            |error| ready(Err(error.clone())),
        )
    }

    fn upsert_store_client(
        &self,
        server_id: &str,
        credentials: &MCPCredentials,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send {
        self.calls.push(format!("upsert {server_id}"));
        self.upserts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((server_id.to_owned(), credentials.clone()));
        if let Some(error) = &self.upsert_error {
            return ready(Err(error.clone()));
        }
        ready(Ok(()))
    }

    fn refresh_registry(
        &self,
        row: ServerRow,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send {
        self.calls.push(format!("refresh {}", row.row.server_id));
        self.refreshed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(row.row.server_id);
        if let Some(error) = &self.refresh_error {
            return ready(Err(error.clone()));
        }
        ready(Ok(()))
    }

    fn is_config_declared(&self, server_id: &str) -> bool {
        self.calls.push(format!("config {server_id}"));
        self.config_declared
    }
}

pub(crate) fn client_redirect_uris(uris: &[&str]) -> Vec<String> {
    uris.iter().map(|uri| (*uri).to_owned()).collect()
}
