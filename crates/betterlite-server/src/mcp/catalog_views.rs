use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::mcp_management_mode::ManagementMode;
use betterlite_db::managed_resource_rows::mcp::McpStatus;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_mcp::access::AccessError;
use betterlite_mcp::registry::resolution::{ResolveError, ServerAccessCheck};
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_server_management::resource_delegation::team_read::TeamReadError;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use self::refusal::HttpRefusal;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::mcp::admin_credential_view::CredentialViewError;
use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp::oauth_browser::reply::request_context;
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
#[cfg(test)]
mod tests;

pub struct CatalogViews<Access, Sources>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    pub(crate) registry: SharedRegistry,
    pub(crate) health: Arc<dyn ports::CatalogHealth>,
    pub(crate) database: Option<Arc<dyn ports::CatalogDatabase>>,
    pub(crate) teams: Arc<dyn ports::CatalogTeams>,
    pub(crate) access: Arc<Access>,
    pub(crate) sources: Arc<Sources>,
    pub(crate) connections: Arc<dyn ports::CatalogConnections>,
    pub(crate) tools: Arc<dyn ports::ToolLister>,
    pub(crate) mode: ManagementMode,
    pub(crate) enable_mcp_registry: bool,
    pub(crate) clock: Arc<dyn ports::CatalogClock>,
    pub(crate) network: TrustedNetworkSettings,
    pub(crate) gateway_name: String,
    pub(crate) gateway_description: String,
    pub(crate) discovery: discovery::DiscoveryCatalog,
}

pub(crate) type CatalogRouteError<Access, Sources> =
    CatalogError<<Access as ServerAccessCheck>::Error, <Sources as AccessibleServerSources>::Error>;

#[derive(Debug, Error)]
pub(crate) enum CatalogError<AccessFailure, SourcesFailure>
where
    AccessFailure: StdError + Send + Sync + 'static,
    SourcesFailure: StdError + Send + Sync + 'static,
{
    #[error("the request was refused")]
    Refusal(HttpRefusal),
    #[error(transparent)]
    Database(#[from] ProxyCheckError),
    #[error(transparent)]
    Tools(#[from] ports::ListToolsError),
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

#[derive(Serialize)]
struct InternalBody {
    error: BTreeMap<&'static str, &'static str>,
}

impl<AccessFailure, SourcesFailure> IntoResponse for CatalogError<AccessFailure, SourcesFailure>
where
    AccessFailure: StdError + Send + Sync + 'static,
    SourcesFailure: StdError + Send + Sync + 'static,
{
    fn into_response(self) -> Response {
        match self {
            Self::Refusal(refusal) => refusal.into_response(),
            Self::Database(error) => HttpRefusal::from_database(&error).into_response(),
            Self::Teams(error) => refusal::team_refusal(&error),
            internal => {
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

pub fn routes<Access, Sources>(state: CatalogViews<Access, Sources>) -> Router
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    use self::discovery::{discover, openapi_registry_route};
    use self::health_routes::health_check_servers;
    use self::registry_feed::mcp_registry;
    use self::server_detail::fetch_server;
    use self::server_list::list_servers;
    use self::small_reads::{access_groups, client_ip, tools};
    Router::new()
        .route("/v1/mcp/tools", get(tools::<Access, Sources>))
        .route(
            "/v1/mcp/access_groups",
            get(access_groups::<Access, Sources>),
        )
        .route(
            "/v1/mcp/network/client-ip",
            get(client_ip::<Access, Sources>),
        )
        .route(
            "/v1/mcp/registry.json",
            get(mcp_registry::<Access, Sources>),
        )
        .route("/v1/mcp/server", get(list_servers::<Access, Sources>))
        .route(
            "/v1/mcp/server/health",
            get(health_check_servers::<Access, Sources>),
        )
        .route(
            "/v1/mcp/server/{server_id}",
            get(fetch_server::<Access, Sources>),
        )
        .route("/v1/mcp/discover", get(discover::<Access, Sources>))
        .route(
            "/v1/mcp/openapi-registry",
            get(openapi_registry_route::<Access, Sources>),
        )
        .with_state(Arc::new(state))
}

pub(crate) fn caller_auth<Access, Sources>(
    caller: Option<Extension<AuthContext>>,
) -> Result<UserAPIKeyAuth, CatalogRouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    default_management_auth(source_key.as_ref()).map_err(CatalogError::DefaultAuth)
}

#[derive(Deserialize)]
struct KeyRoleText {
    #[serde(default)]
    user_role: Option<UserRole>,
}

pub(crate) fn role_text(auth: &UserAPIKeyAuth) -> String {
    let Ok(encoded) = serde_json::to_string(auth) else {
        return String::from("None");
    };
    let Ok(view) = serde_json::from_str::<KeyRoleText>(&encoded) else {
        return String::from("None");
    };
    view.user_role
        .map_or_else(|| String::from("None"), |role| role.to_string())
}

pub(crate) fn require_admin_view<Access, Sources>(
    auth: &UserAPIKeyAuth,
    message: &str,
) -> Result<(), CatalogRouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    if user_api_key_has_admin_view(auth) {
        return Ok(());
    }
    let detail = format!("{message} Your role={}", role_text(auth));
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

pub(crate) struct RequestFacts {
    pub(crate) client_ip: Option<String>,
    pub(crate) base_url: String,
}

pub(crate) fn request_facts(parts: &Parts, settings: &TrustedNetworkSettings) -> RequestFacts {
    let context = request_context(parts, settings);
    let client_ip = context.snapshot.client_ip;
    RequestFacts {
        client_ip,
        base_url: context.base_url,
    }
}
