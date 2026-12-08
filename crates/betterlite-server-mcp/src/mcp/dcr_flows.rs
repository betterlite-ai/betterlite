pub mod mint;
pub mod persisted;
pub mod register;
pub mod shared;

pub(crate) mod tests;

use std::future::Future;
use std::sync::Arc;

use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp_stored_contracts::{JsonValue, MCPCredentials};
use betterlite_mcp::redirect_trust::RedirectAllowlists;
use betterlite_mcp::server_record::{MCPServer, OAuth2Flow};
use betterlite_models::decisions::Json;
use serde::Serialize;
use thiserror::Error;

use crate::mcp::oauth_routes::ports::{FlowError, FlowReply};
use betterlite_server_guardrails::failure_hook::ports::Clock;

// One upstream reply as the register flow reads it: the status, the decoded text and its content type.
#[derive(Clone, Debug)]
pub struct UpstreamReply {
    pub status: u16,
    pub body: String,
    pub content_type: Option<String>,
}

// The HTTP client never got an answer: a connect, DNS, TLS or timeout failure rather than a status.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[error("{message}")]
pub struct TransportFailure {
    pub message: String,
}

// A store or registry call failed; every flow that hits one logs it and answers the client anyway.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[error("{message}")]
pub struct StoreFailure {
    pub message: String,
}

// The row a persisted client lives on, with the credentials blob the same read resolved.
#[derive(Clone, Debug)]
pub struct ServerRow {
    pub credentials: Option<JsonValue>,
    pub row: McpServerTable,
}

// LiteLLM's UpdateMCPServerRequest for a DCR client: credentials under oauth2_flow authorization_code.
#[derive(Clone, Debug)]
pub struct DcrUpdate {
    pub server_id: String,
    pub credentials: MCPCredentials,
    pub oauth2_flow: OAuth2Flow,
    pub token_url: Option<String>,
}

#[derive(Clone, Debug)]
pub enum DcrUpdateOutcome {
    Updated(Box<ServerRow>),
    NotFound,
    IdentifierConflict,
}

pub trait DiscoveryJoin: Send + Sync {
    // global_mcp_server_manager.ensure_oauth_metadata_discovered
    fn ensure_endpoints(
        &self,
        server: &MCPServer,
    ) -> impl Future<Output = Result<MCPServer, FlowError>> + Send;
}

pub trait UpstreamHttp: Send + Sync {
    // the Oauth2Register provider client, sending Content-Type and Accept application/json
    fn post_json(
        &self,
        url: &str,
        body: &Json,
    ) -> impl Future<Output = Result<UpstreamReply, TransportFailure>> + Send;
}

// Which side presented the client credentials upstream: the server row's client or the caller's.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    GatewayStored,
    CallerSupplied,
}

// classify_upstream_token_rejection's result: an invalid_grant the bridge refresh arm re-maps, and the reply.
#[derive(Clone, Debug)]
pub struct TokenFaultOutcome {
    pub invalid_grant: bool,
    pub reply: FlowReply,
}

pub trait FaultRenderer: Send + Sync {
    // dcr_fault_detail(classify_upstream_dcr_rejection(reply, log_context))
    fn dcr_rejection(&self, reply: &UpstreamReply, log_context: &str) -> (u16, Json);

    // render_token_fault(classify_upstream_token_rejection(reply, source, log_context))
    fn token_rejection(
        &self,
        reply: &UpstreamReply,
        source: CredentialSource,
        log_context: &str,
    ) -> TokenFaultOutcome;

    // render_token_fault(UpstreamProtocolFault(note))
    fn protocol_fault(&self, note: &str) -> FlowReply;
}

pub trait ClientStore: Send + Sync {
    fn server_row(
        &self,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<ServerRow>, StoreFailure>> + Send;

    fn store_client(
        &self,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<JsonValue>, StoreFailure>> + Send;

    fn update_server_credentials(
        &self,
        data: DcrUpdate,
    ) -> impl Future<Output = Result<DcrUpdateOutcome, StoreFailure>> + Send;

    fn upsert_store_client(
        &self,
        server_id: &str,
        credentials: &MCPCredentials,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send;

    fn refresh_registry(
        &self,
        row: ServerRow,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send;

    fn is_config_declared(&self, server_id: &str) -> bool;
}

// Every collaborator the DCR flows need, held in one value rather than in module globals.
pub struct DcrFlows<Join, Http, Faults, Store, Crypt> {
    pub join: Join,
    pub http: Http,
    pub faults: Faults,
    pub store: Store,
    pub decryptor: Crypt,
    pub redirect_allowlists: Arc<RedirectAllowlists>,
    pub clock: Arc<dyn Clock>,
    pub mint: mint::MintState,
}
