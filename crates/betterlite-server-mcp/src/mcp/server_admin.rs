use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Extension;
use axum::Router;
use axum::routing::delete as delete_method;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::resolution::ResolveError;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_payload::PayloadError;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;
use thiserror::Error;

use crate::mcp::admin_credential_view::CredentialViewError;
use crate::mcp::server_writes::ServerWriteError;
use crate::proxy_config_state::error::ConfigStateError;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::json_body::BodyError;
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};

use self::error::Issue;

pub(crate) mod error;
pub(crate) mod ports;
pub(crate) mod shared;

mod create;
mod delete;
mod import;
mod public_servers;
mod tests;
mod update;

const CREATE_SERVER: &str = "add_mcp_server";
const IMPORT_SERVERS: &str = "import_mcp_servers";
const EDIT_SERVER: &str = "edit_mcp_server";
const REMOVE_SERVER: &str = "remove_mcp_server";

const CREATE_PATH: &str = "/v1/mcp/server";
const IMPORT_PATH: &str = "/v1/mcp/server/import";
const SERVER_PATH: &str = "/v1/mcp/server/{server_id}";
const MAKE_PUBLIC_PATH: &str = "/v1/mcp/make_public";

const DATABASE_MESSAGE: &str = "Database not connected. Connect a database to your proxy";
const DATABASE_WITH_DOCS_MESSAGE: &str = "Database not connected. Connect a database to your proxy - https://docs.litellm.ai/docs/simple_proxy#managing-auth---virtual-keys";

const CREATE_FORBIDDEN: &str = "User does not have permission to create mcp servers. You can only create mcp servers if you are a PROXY_ADMIN.";
const IMPORT_FORBIDDEN: &str = "User does not have permission to import mcp servers. You can only import mcp servers if you are a PROXY_ADMIN.";
const UPDATE_FORBIDDEN: &str =
    "Call not allowed to update MCP server. User is not a proxy admin. route=PUT /v1/mcp/server";
const DELETE_FORBIDDEN: &str =
    "Call not allowed to delete MCP server. User is not a proxy admin. route=DELETE /v1/mcp/server";
const PUBLIC_FORBIDDEN: &str = "Only proxy admins can update public mcp servers. Your role=";
const DISCOVERY_NOT_ELIGIBLE: &str = "per_server_oauth_discovery is only supported for auth_type oauth2 with oauth2_flow authorization_code and without delegate_auth_to_upstream.";

// The ports and values the five routes read; B8627 builds this once in the composition root
#[derive(Clone)]
pub struct ServerAdmin {
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) store: Arc<dyn ports::McpServerStore>,
    pub(crate) registry: SharedRegistry,
    pub(crate) mutator: Arc<dyn ports::McpRegistryAdmin>,
    pub(crate) rules: PayloadRules,
    pub(crate) sso: SsoIdentityBridgeSettings,
    pub(crate) tokens: Arc<dyn ports::McpTokenMaintenance>,
    pub(crate) config: Arc<dyn ports::ConfigStore>,
    pub(crate) public_servers: Arc<dyn ports::PublicServerSetting>,
}

// B865's wrapper around one handler: these routes send no alert and no span, and evict no cached key
pub(crate) fn manage<'handler, R, Call, Fut>(
    caller: Option<Extension<AuthContext>>,
    function_name: &'static str,
    body: Call,
) -> Pin<Box<dyn Future<Output = Result<R, AdminError>> + Send + 'handler>>
where
    R: Serialize + Send + Sync + 'handler,
    Call: FnOnce(UserAPIKeyAuth) -> Fut + Send + 'handler,
    Fut: Future<Output = Result<R, AdminError>> + Send + 'handler,
{
    Box::pin(async move {
        let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
        let auth = default_management_auth(source_key.as_ref()).map_err(AdminError::DefaultAuth)?;
        let limits = ApiLimits::default();
        let body_settings = RequestBodySettings::default();
        let effects = NoEffects;
        let deps = no_effect_deps(&body_settings, &limits, &effects, &auth);
        let call = ManagementCall {
            function_name,
            request_kwargs: JsonObject::new(),
            data: None,
            user_api_key_dict: source_key.as_ref(),
            parent_otel_span: None,
            http_request: None,
        };
        let body_auth = auth.clone();
        // the wrapper future is past clippy's 16 KiB limit, so it lives on the heap here
        let wrapped =
            management_endpoint_wrapper::<R, AdminError, _, NoEffects, NoEffects, NoEffects>(
                call,
                deps,
                async move {
                    body(body_auth).await.map_err(|error| {
                        let exception = error.facts();
                        ManagementFailure { exception, error }
                    })
                },
            );
        Box::pin(wrapped).await
    })
}

// LiteLLM mounts this router at /v1/mcp only, so the paths carry the whole prefix
pub fn routes(state: ServerAdmin) -> Router {
    Router::new()
        .route(
            CREATE_PATH,
            post(create::add_mcp_server).put(update::edit_mcp_server),
        )
        .route(IMPORT_PATH, post(import::import_mcp_servers))
        .route(SERVER_PATH, delete_method(delete::remove_mcp_server))
        .route(
            MAKE_PUBLIC_PATH,
            post(public_servers::make_mcp_servers_public),
        )
        .with_state(state)
}

// Every failure the routes answer with, one variant per cause; error::AdminError maps each to a status and a detail
#[derive(Debug, Error)]
pub(crate) enum AdminError {
    #[error(transparent)]
    Database(#[from] ProxyCheckError),
    #[error(transparent)]
    Payload(#[from] PayloadError),
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error("the request body failed FastAPI request validation")]
    InvalidBody { issues: Vec<Issue> },
    #[error("{}", CREATE_FORBIDDEN)]
    CreateForbidden,
    #[error("{}", IMPORT_FORBIDDEN)]
    ImportForbidden,
    #[error("{}", UPDATE_FORBIDDEN)]
    UpdateForbidden,
    #[error("{}", DELETE_FORBIDDEN)]
    DeleteForbidden,
    #[error("{}{role}", PUBLIC_FORBIDDEN)]
    PublicForbidden { role: String },
    #[error("MCP Server with id {server_id} is special and cannot be used.")]
    ReservedId { server_id: String },
    #[error("MCP Server with id {server_id} already exists. Cannot create another.")]
    AlreadyExists { server_id: String },
    #[error("{message}")]
    Conflict { message: String },
    #[error("{}", DISCOVERY_NOT_ELIGIBLE)]
    DiscoveryNotEligible,
    #[error(
        "dcr_bridge is only supported for auth_type true_passthrough or oauth_delegate (stored auth_type: {stored}). Include the server's auth_type in the update payload or configure one of the client-forwarded token modes first."
    )]
    DcrNotAllowed { stored: String },
    #[error("MCP Server not found, passed server_id={server_id}")]
    NotFoundUpdate { server_id: String },
    #[error("MCP Server not found, passed server_id={server_id}")]
    NotFoundDelete { server_id: String },
    #[error("MCP Server with ID {server_id} not found")]
    PublicNotFound { server_id: String },
    #[error("Error creating mcp server: {source}")]
    CreateFailed {
        #[source]
        source: ServerWriteError,
    },
    #[error("{message}")]
    PublicFailed { message: String },
    #[error("{source}")]
    PublicStoreFailed {
        #[source]
        source: ConfigStateError,
    },
    #[error("the MCP server row could not be read")]
    Lookup(#[source] McpTableError),
    #[error("the MCP server could not be resolved")]
    Resolve(#[source] ResolveError),
    #[error("the MCP server write failed")]
    Write(#[source] ServerWriteError),
    #[error("the MCP registry mutation failed")]
    Registry(#[source] MutationError),
    #[error("the MCP server credentials could not be redacted")]
    Redaction(#[source] CredentialViewError),
    #[error("the management default auth could not be built")]
    DefaultAuth(#[source] AuthError),
}
