use std::collections::BTreeMap;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{MethodFilter, get, on};
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::resolution::{
    AuthorizeDetails, AuthorizeError, AuthorizeOptions, DbLookup, NonAdminMissing,
    ResolutionSource, ResolveError, ResolvedServer, ServerAccessCheck, authorize_server,
};
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry::table::ServerTables as _;

use crate::mcp::management_access::get_prisma_client_or_throw;
use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp::management_visibility::MISSING_USER_ID;

use super::UserCredentialRoutesState;
use super::body::{InputRefusal, Issue};
use super::error::{DATABASE_NOT_CONNECTED, HttpRefusal, RouteError, UserCredentialRouteError};

mod byok;
mod oauth;
mod oauth_status;
mod server_list;
mod user_list;

pub(crate) const USER_CREDENTIAL_PATH: &str = "/v1/mcp/server/{server_id}/user-credential";
pub(crate) const OAUTH_CREDENTIAL_PATH: &str = "/v1/mcp/server/{server_id}/oauth-user-credential";
pub(crate) const OAUTH_STATUS_PATH: &str =
    "/v1/mcp/server/{server_id}/oauth-user-credential/status";
pub(crate) const USER_CREDENTIALS_PATH: &str = "/v1/mcp/user-credentials";
pub(crate) const SERVER_CREDENTIALS_PATH: &str = "/v1/mcp/server/{server_id}/user-credentials";

const STORE_BYOK: &str = "store_mcp_user_credential";
const DELETE_BYOK: &str = "delete_mcp_user_credential";
const STORE_OAUTH: &str = "store_mcp_oauth_user_credential";
const DELETE_OAUTH: &str = "delete_mcp_oauth_user_credential";
const OAUTH_STATUS: &str = "get_mcp_oauth_user_credential_status";
const LIST_USER_CREDENTIALS: &str = "list_mcp_user_credentials";
const LIST_SERVER_CREDENTIALS: &str = "list_mcp_server_user_credentials";

const USER_ID: &str = "user_id";
const TOO_SHORT: &str = "String should have at least 1 character";

pub(super) fn caller_user_id(auth: &UserAPIKeyAuth) -> Result<String, HttpRefusal> {
    key_identity(auth)
        .user_id
        .filter(|user_id| !user_id.is_empty())
        .ok_or_else(|| HttpRefusal::new(StatusCode::BAD_REQUEST, MISSING_USER_ID))
}

// FastAPI reads a scalar query parameter as its last value and enforces min_length before the handler
pub(super) fn query_user_id(raw: Option<&str>) -> Result<Option<String>, InputRefusal> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let mut found: Option<String> = None;
    for (name, value) in form_urlencoded::parse(text.as_bytes()) {
        if name.as_ref() == USER_ID {
            found = Some(value.into_owned());
        }
    }
    if found.as_deref().is_some_and(str::is_empty) {
        return Err(InputRefusal::Validation(vec![Issue {
            kind: "string_too_short",
            loc: vec![String::from("query"), String::from(USER_ID)],
            msg: TOO_SHORT,
        }]));
    }
    Ok(found)
}

// LiteLLM's get_prisma_client_or_throw: the handle is only checked for presence, the store owns the reads
pub(super) fn ensure_database<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
) -> Result<(), RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    let _database = get_prisma_client_or_throw(state.database.as_deref(), DATABASE_NOT_CONNECTED)
        .map_err(|error| HttpRefusal::from_database(&error))
        .map_err(UserCredentialRouteError::Refusal)?;
    Ok(())
}

// the database row first, then the registry record, each read without holding the other's lock
async fn resolve_server(
    db_lookup: &dyn DbLookup,
    servers: &SharedRegistry,
    server_id: &str,
) -> Result<Option<ResolvedServer>, ResolveError> {
    let db_table = db_lookup.db_table(server_id).await?;
    if let Some(table) = db_table {
        return Ok(Some(ResolvedServer {
            table,
            runtime: None,
            source: ResolutionSource::Db,
        }));
    }
    let registry = servers.read().await;
    Ok(registry
        .server_by_id(server_id, None)
        .map(|runtime| ResolvedServer {
            table: registry.server_table(runtime),
            runtime: Some(runtime.clone()),
            source: ResolutionSource::Registry,
        }))
}

// the access check's failures as this route's 404, 403 or 500
fn authorized_table<Access, Sources>(
    authorized: Result<ResolvedServer, AuthorizeError<<Access as ServerAccessCheck>::Error>>,
) -> Result<McpServerTable, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    match authorized {
        Ok(server) => Ok(server.table),
        Err(AuthorizeError::NotFound(detail)) => Err(UserCredentialRouteError::Refusal(
            HttpRefusal::from_detail(StatusCode::NOT_FOUND, detail),
        )),
        Err(AuthorizeError::Forbidden(detail)) => Err(UserCredentialRouteError::Refusal(
            HttpRefusal::from_detail(StatusCode::FORBIDDEN, detail),
        )),
        Err(AuthorizeError::Access(source)) => Err(UserCredentialRouteError::Access(source)),
    }
}

// B10135's _authorize_and_fetch_mcp_server in lock-free phases: database row, registry snapshot, access check
pub(super) async fn authorized_server<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
) -> Result<McpServerTable, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    let resolved = resolve_server(state.db_lookup.as_ref(), &state.registry, server_id)
        .await
        .map_err(UserCredentialRouteError::Lookup)?;
    let authorized = authorize_server(
        resolved,
        auth,
        state.access.as_ref(),
        AuthorizeOptions {
            is_admin_view: user_api_key_has_admin_view(auth),
            allow_catalog_view: false,
            non_admin_missing: NonAdminMissing::Forbidden,
        },
        // the 404 and 403 bodies B10135's _authorize_and_fetch_mcp_server raises for this lookup
        AuthorizeDetails {
            not_found: BTreeMap::from([(
                "error".to_owned(),
                format!("MCP Server {server_id} not found"),
            )]),
            forbidden: BTreeMap::from([(
                "error".to_owned(),
                format!(
                    "User does not have permission to access mcp server with id {server_id}. You can only manage mcp servers that you have access to."
                ),
            )]),
        },
    )
    .await;
    authorized_table::<Access, Sources>(authorized)
}

// LiteLLM mounts the management router at /v1/mcp only, so these paths carry the whole prefix
pub fn routes<Access, Sources>(state: UserCredentialRoutesState<Access, Sources>) -> Router
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    let credentials = MethodFilter::POST.or(MethodFilter::DELETE);
    Router::new()
        .route(
            USER_CREDENTIAL_PATH,
            on(credentials, byok::user_credential::<Access, Sources>),
        )
        .route(
            OAUTH_CREDENTIAL_PATH,
            on(credentials, oauth::oauth_user_credential::<Access, Sources>),
        )
        .route(
            OAUTH_STATUS_PATH,
            get(oauth_status::oauth_credential_status::<Access, Sources>),
        )
        .route(
            USER_CREDENTIALS_PATH,
            get(user_list::list_user_credentials::<Access, Sources>),
        )
        .route(
            SERVER_CREDENTIALS_PATH,
            get(server_list::list_server_credentials::<Access, Sources>),
        )
        .with_state(state)
}
