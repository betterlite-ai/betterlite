use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::routing::{delete, get, post, put};
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::McpIdentifierConflict;
use betterlite_db::mcp::table_access::types::{MCPSubmissionsSummary, McpTableError};
use betterlite_db::mcp_stored_contracts::PinnedMCPTool;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use betterlite_mcp::server_payload::rules::identifier_conflict_message;
use betterlite_mcp::server_payload::{PayloadError, RequestError};
use betterlite_mcp::server_record::MCPServer;
use serde::Deserialize;
use thiserror::Error;

use crate::failure_hook::ports::Clock;
use crate::mcp::admin_credential_view::CredentialViewError;
use crate::mcp::server_writes::{CreatedServer, ServerWriteError};
use crate::proxy_helpers::checks::ProxyCheckError;
use crate::search_tool_routes::body::BodyError;

use self::error::{
    ALREADY_ACTIVE, ALREADY_REJECTED, APPROVE_FORBIDDEN, PIN_FORBIDDEN, REGISTER_ADMIN_FORBIDDEN,
    REJECT_FORBIDDEN, STDIO_FORBIDDEN, SUBMISSIONS_FORBIDDEN, TEAM_REQUIRED, UNPIN_FORBIDDEN,
};
use self::pinning::{PIN_PATH, UNPIN_PATH};
use self::review::{APPROVE_PATH, REJECT_PATH};
use self::submissions::{REGISTER_PATH, SUBMISSIONS_PATH};

mod error;
mod pinning;
mod review;
mod shared;
mod submissions;
mod tests;

const DATABASE_MESSAGE: &str = "Database not connected. Connect a database to your proxy";

// B4711's reads and writes, plus the create the register route needs; B8625 implements each over the stored call
#[async_trait]
pub(crate) trait DbReads: Send + Sync {
    async fn get_mcp_server(
        &self,
        server_id: &str,
    ) -> Result<Option<McpServerTable>, McpTableError>;

    async fn get_mcp_submissions(&self) -> Result<MCPSubmissionsSummary, McpTableError>;

    async fn approve_mcp_server(
        &self,
        server_id: &str,
        touched_by: &str,
    ) -> Result<McpServerTable, McpTableError>;

    async fn reject_mcp_server(
        &self,
        server_id: &str,
        touched_by: &str,
        review_notes: Option<&str>,
    ) -> Result<McpServerTable, McpTableError>;

    async fn set_mcp_server_pinned_tools(
        &self,
        server_id: &str,
        pinned_tools: Option<&BTreeMap<String, PinnedMCPTool>>,
        touched_by: &str,
    ) -> Result<Option<McpServerTable>, McpTableError>;

    async fn create_if_identifier_free(
        &self,
        payload: &NewMCPServerRequest,
        touched_by: &str,
    ) -> Result<CreatedServer, ServerWriteError>;
}

// B4731's get_mcp_server_by_id with no client ip, so the pin lookup never hides an IP-blocked server
#[async_trait]
pub(crate) trait RegistryView: Send + Sync {
    async fn server_by_id(&self, server_id: &str) -> Option<MCPServer>;
}

// B6765's update_server and reload_servers_from_database, in that order
#[async_trait]
pub(crate) trait RegistryReload: Send + Sync {
    async fn update(&self, record: &McpServerTable) -> Result<(), MutationError>;

    async fn reload(&self) -> Result<(), MutationError>;
}

// B6591's invalidate_byom_submitted_servers_cache: a null submitter does nothing
#[async_trait]
pub(crate) trait SubmitterCache: Send + Sync {
    async fn invalidate_submitted(&self, user_id: Option<&str>);
}

// B8625 maps B4727's fetch failures here; an HTTPException keeps its status, any other answer is the generic 500
#[derive(Debug, Error)]
pub enum CatalogFetchError {
    #[error("{message}")]
    Exception {
        status: StatusCode,
        message: String,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    #[error("the upstream tool catalog could not be fetched")]
    Failed {
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
}

// B4727's fetch_pinnable_tool_catalog over the registry record, the caller's request and its key
#[async_trait]
pub(crate) trait CatalogFetcher: Send + Sync {
    async fn fetch_pinnable(
        &self,
        server: &MCPServer,
        request: &Parts,
        auth: &UserAPIKeyAuth,
    ) -> Result<BTreeMap<String, PinnedMCPTool>, CatalogFetchError>;
}

// B8625's legacy management hooks plus the caller's live span, which the auth record keeps as a marker only
#[async_trait]
pub(crate) trait ManagementTracing: Send + Sync {
    fn parent_span(&self, auth: &UserAPIKeyAuth) -> Option<LiveSpan>;

    async fn emit_success(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), ManagementTracingError>;

    async fn emit_failure(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), ManagementTracingError>;
}

// A hook failure only reaches the wrapper's debug log, so its cause stays typed behind that message
#[derive(Debug, Error)]
pub enum ManagementTracingError {
    #[error("the management span hook failed")]
    Hook(#[source] Box<dyn StdError + Send + Sync>),
}

// The ports and values the six routes read; B8625 builds this once with a struct literal
#[derive(Clone)]
pub struct SubmissionReview {
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) store: Arc<dyn DbReads>,
    pub(crate) registry: SharedRegistry,
    pub(crate) view: Arc<dyn RegistryView>,
    pub(crate) mutator: Arc<dyn RegistryReload>,
    pub(crate) submitter_cache: Arc<dyn SubmitterCache>,
    pub(crate) catalog: Arc<dyn CatalogFetcher>,
    pub(crate) tracing: Arc<dyn ManagementTracing>,
    pub(crate) otel_v2_enabled: bool,
    pub(crate) body_settings: RequestBodySettings,
    pub(crate) limits: ApiLimits,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) rules: PayloadRules,
    pub(crate) required_fields: Vec<String>,
}

// LiteLLM mounts this router at /v1/mcp only, and "submissions" and "register" are literal segments
pub fn routes(state: SubmissionReview) -> Router {
    Router::new()
        .route(
            SUBMISSIONS_PATH,
            get(submissions::get_mcp_server_submissions),
        )
        .route(REGISTER_PATH, post(submissions::register_mcp_server))
        .route(PIN_PATH, post(pinning::pin_mcp_server_tools))
        .route(UNPIN_PATH, delete(pinning::unpin_mcp_server_tools))
        .route(APPROVE_PATH, put(review::approve_mcp_server_submission))
        .route(REJECT_PATH, put(review::reject_mcp_server_submission))
        .with_state(state)
}

// The reject body: an omitted or null note keeps the stored one, so the field defaults to None
#[derive(Debug, Deserialize)]
pub(crate) struct RejectMcpServerRequest {
    #[serde(default)]
    pub(crate) review_notes: Option<String>,
}

// Every failure the six routes answer with, one variant per cause; error::ReviewError maps each to a status and detail
#[derive(Debug, Error)]
pub(crate) enum ReviewError {
    #[error(transparent)]
    Database(#[from] ProxyCheckError),
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error("the request body failed FastAPI request validation")]
    InvalidBody {
        #[source]
        source: RequestError,
    },
    #[error(transparent)]
    Payload(#[from] PayloadError),
    #[error("the MCP server row could not be read or written")]
    Store(#[source] McpTableError),
    #[error("the MCP registry mutation failed")]
    Registry(#[source] MutationError),
    #[error("the MCP server credentials could not be redacted")]
    Redaction(#[source] CredentialViewError),
    #[error(transparent)]
    Catalog(#[from] CatalogFetchError),
    #[error("{}", SUBMISSIONS_FORBIDDEN)]
    SubmissionsForbidden,
    #[error("{}", PIN_FORBIDDEN)]
    PinForbidden,
    #[error("{}", UNPIN_FORBIDDEN)]
    UnpinForbidden,
    #[error("{}", APPROVE_FORBIDDEN)]
    ApproveForbidden,
    #[error("{}", REJECT_FORBIDDEN)]
    RejectForbidden,
    #[error("{}", REGISTER_ADMIN_FORBIDDEN)]
    RegisterAdminForbidden,
    #[error("{}", TEAM_REQUIRED)]
    TeamRequired,
    #[error("{}", STDIO_FORBIDDEN)]
    StdioForbidden,
    #[error("MCP server '{server_id}' not found in the database.")]
    NotFoundInDatabase { server_id: String },
    #[error("MCP server '{server_id}' not found.")]
    NotFound { server_id: String },
    #[error("{}", ALREADY_ACTIVE)]
    AlreadyActive,
    #[error("{}", ALREADY_REJECTED)]
    AlreadyRejected,
    #[error("MCP server '{server_id}' exposes no tools that pass the guardrails; nothing to pin.")]
    EmptyCatalog { server_id: String },
    #[error("{}", identifier_conflict_message(.conflict))]
    IdentifierConflict { conflict: McpIdentifierConflict },
    #[error("Error registering mcp server: {source}")]
    RegisterFailed {
        #[source]
        source: ServerWriteError,
    },
    #[error("the management default auth could not be built")]
    DefaultAuth(#[source] AuthError),
}
