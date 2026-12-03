use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sections::mcp_management_mode::ManagementMode;
use betterlite_db::managed_resource_rows::mcp::McpStatus;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_mcp::access::AccessError;
use betterlite_mcp::registry::resolution::{AuthorizeError, ResolveError, ServerAccessCheck};
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_server_management::resource_delegation::team_read::TeamReadError;
use serde::Serialize;
use thiserror::Error;

use self::discovery::{discover, openapi_registry_route};
use self::health_routes::health_check_servers;
use self::refusal::HttpRefusal;
use self::registry_feed::mcp_registry;
use self::server_detail::fetch_server;
use self::server_list::list_servers;
use self::small_reads::{access_groups, client_ip, tools};
use crate::mcp::admin_credential_view::CredentialViewError;
use crate::mcp::management_server_access::AccessibleServerSources;
use crate::proxy_helpers::checks::ProxyCheckError;

pub(crate) mod discovery;
mod health_routes;
pub(crate) mod ports;
mod query;
mod refusal;
mod registry_feed;
mod server_detail;
mod server_list;
mod small_reads;
mod tests;

pub struct CatalogViews<Access, Sources, ToolsFailure, HealthFailure>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    pub(crate) registry: SharedRegistry,
    pub(crate) health: Arc<dyn ports::CatalogHealth<Error = HealthFailure>>,
    pub(crate) database: Option<Arc<dyn ports::CatalogDatabase>>,
    pub(crate) teams: Arc<dyn ports::CatalogTeams>,
    pub(crate) access: Arc<Access>,
    pub(crate) sources: Arc<Sources>,
    pub(crate) connections: Arc<dyn ports::CatalogConnections>,
    pub(crate) tools: Arc<dyn ports::ToolLister<Error = ToolsFailure>>,
    pub(crate) mode: ManagementMode,
    pub(crate) enable_mcp_registry: bool,
    pub(crate) prefix_policy: PrefixPolicy,
    pub(crate) clock: Arc<dyn ports::CatalogClock>,
    pub(crate) network: TrustedNetworkSettings,
    pub(crate) gateway_name: String,
    pub(crate) gateway_description: String,
    pub(crate) discovery: discovery::DiscoveryCatalog,
}

pub(crate) type CatalogRouteError<Access, Sources, ToolsFailure> = CatalogError<
    <Access as ServerAccessCheck>::Error,
    <Sources as AccessibleServerSources>::Error,
    ToolsFailure,
>;

#[derive(Debug, Error)]
pub(crate) enum CatalogError<AccessFailure, SourcesFailure, ToolsFailure>
where
    AccessFailure: StdError + Send + Sync + 'static,
    SourcesFailure: StdError + Send + Sync + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
{
    #[error("the request was refused")]
    Refusal(HttpRefusal),
    #[error(transparent)]
    Database(#[from] ProxyCheckError),
    #[error("the MCP tool listing failed")]
    Tools(#[source] ToolsFailure),
    #[error(transparent)]
    Lookup(#[from] ResolveError),
    #[error("the MCP server access check failed")]
    Access(#[source] AccessFailure),
    #[error("the accessible MCP servers could not be listed")]
    Sources(#[source] SourcesFailure),
    #[error(transparent)]
    Teams(#[from] TeamLookupError),
    #[error(transparent)]
    TeamGrants(#[from] TeamReadError<McpTableError>),
    #[error(transparent)]
    Tables(#[from] McpTableError),
    #[error(transparent)]
    Redaction(#[from] CredentialViewError),
    #[error(transparent)]
    Registry(#[from] MutationError),
    #[error(transparent)]
    Connections(#[from] AccessError),
    #[error(transparent)]
    DefaultAuth(#[from] AuthError),
}

impl<AccessFailure, SourcesFailure, ToolsFailure> From<AuthorizeError<AccessFailure>>
    for CatalogError<AccessFailure, SourcesFailure, ToolsFailure>
where
    AccessFailure: StdError + Send + Sync + 'static,
    SourcesFailure: StdError + Send + Sync + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
{
    fn from(error: AuthorizeError<AccessFailure>) -> Self {
        match error {
            AuthorizeError::NotFound(detail) => {
                Self::Refusal(HttpRefusal::object(StatusCode::NOT_FOUND, detail))
            }
            AuthorizeError::Forbidden(detail) => {
                Self::Refusal(HttpRefusal::object(StatusCode::FORBIDDEN, detail))
            }
            AuthorizeError::Access(source) => Self::Access(source),
        }
    }
}

#[derive(Serialize)]
struct InternalBody {
    error: BTreeMap<&'static str, &'static str>,
}

impl<AccessFailure, SourcesFailure, ToolsFailure> IntoResponse
    for CatalogError<AccessFailure, SourcesFailure, ToolsFailure>
where
    AccessFailure: StdError + Send + Sync + 'static,
    SourcesFailure: StdError + Send + Sync + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
{
    fn into_response(self) -> Response {
        match self {
            Self::Refusal(refusal) => refusal.into_response(),
            Self::Database(error) => HttpRefusal::from_database(&error).into_response(),
            Self::Teams(error) => refusal::team_refusal(&error),
            internal @ Self::Tools(_)
            | internal @ Self::Lookup(_)
            | internal @ Self::Access(_)
            | internal @ Self::Sources(_)
            | internal @ Self::TeamGrants(_)
            | internal @ Self::Tables(_)
            | internal @ Self::Redaction(_)
            | internal @ Self::Registry(_)
            | internal @ Self::Connections(_)
            | internal @ Self::DefaultAuth(_) => {
                tracing::error!(error = %internal, "the MCP catalog request failed");
                let body = InternalBody {
                    error: BTreeMap::from([
                        ("message", "Internal server error"),
                        ("type", "internal_server_error"),
                    ]),
                };
                (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
            }
        }
    }
}

pub fn routes<Access, Sources, ToolsFailure, HealthFailure>(
    state: CatalogViews<Access, Sources, ToolsFailure, HealthFailure>,
) -> Router
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    Router::new()
        .route(
            "/v1/mcp/tools",
            get(tools::<Access, Sources, ToolsFailure, HealthFailure>),
        )
        .route(
            "/v1/mcp/access_groups",
            get(access_groups::<Access, Sources, ToolsFailure, HealthFailure>),
        )
        .route(
            "/v1/mcp/network/client-ip",
            get(client_ip::<Access, Sources, ToolsFailure, HealthFailure>),
        )
        .route(
            "/v1/mcp/registry.json",
            get(mcp_registry::<Access, Sources, ToolsFailure, HealthFailure>),
        )
        .route(
            "/v1/mcp/server",
            get(list_servers::<Access, Sources, ToolsFailure, HealthFailure>),
        )
        .route(
            "/v1/mcp/server/health",
            get(health_check_servers::<Access, Sources, ToolsFailure, HealthFailure>),
        )
        .route(
            "/v1/mcp/server/{server_id}",
            get(fetch_server::<Access, Sources, ToolsFailure, HealthFailure>),
        )
        .route(
            "/v1/mcp/discover",
            get(discover::<Access, Sources, ToolsFailure, HealthFailure>),
        )
        .route(
            "/v1/mcp/openapi-registry",
            get(openapi_registry_route::<Access, Sources, ToolsFailure, HealthFailure>),
        )
        .with_state(Arc::new(state))
}

pub(crate) fn require_admin_view<Access, Sources, ToolsFailure>(
    auth: &UserAPIKeyAuth,
    message: &str,
) -> Result<(), CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
{
    if user_api_key_has_admin_view(auth) {
        return Ok(());
    }
    let role = key_identity(auth)
        .user_role
        .map_or_else(|| String::from("None"), |name| name.to_string());
    let detail = format!("{message} Your role={role}");
    Err(CatalogError::Refusal(HttpRefusal::object(
        StatusCode::FORBIDDEN,
        BTreeMap::from([(String::from("error"), detail)]),
    )))
}

#[must_use]
pub(crate) fn response_status(
    status: Option<McpStatus>,
    include_reachability: bool,
) -> Option<McpStatus> {
    if status == Some(McpStatus::Reachable) && !include_reachability {
        return Some(McpStatus::Unknown);
    }
    status
}
