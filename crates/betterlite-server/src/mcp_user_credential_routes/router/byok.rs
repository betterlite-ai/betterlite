use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use crate::auth::auth_identity::AuthContext;
use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp::management_visibility::resolve_credential_target_user_id; // ast-grep-ignore: no-long-names
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::body::user_credential::decode_user_credential_request;
use crate::mcp_user_credential_routes::error::{
    BYOK_NOT_SUPPORTED, HttpRefusal, RouteError, UserCredentialRouteError,
};
use crate::mcp_user_credential_routes::types::{
    MCPUserCredentialRequest, MCPUserCredentialResponse,
};

use super::{
    DELETE_BYOK, STORE_BYOK, authorized_server, caller_user_id, ensure_database, query_user_id,
};

// FastAPI validates the body and the user_id query before the handler, so a 422 never reaches B865's wrapper
pub(super) async fn user_credential<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    Path(server_id): Path<String>,
    (method, headers, RawQuery(raw)): (Method, HeaderMap, RawQuery),
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<MCPUserCredentialResponse>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    // on() routes only POST and DELETE here, so the final branch is the store
    let routes = &state;
    if method == Method::DELETE {
        let requested = query_user_id(raw.as_deref())?;
        return state
            .manage(caller, DELETE_BYOK, move |auth| async move {
                delete_byok(routes, &auth, &server_id, requested.as_deref()).await
            })
            .await
            .map(Json);
    }
    let request = decode_user_credential_request(headers.get(CONTENT_TYPE), &body)?;
    state
        .manage(caller, STORE_BYOK, move |auth| async move {
            store_byok(routes, &auth, &server_id, &request).await
        })
        .await
        .map(Json)
}

// LiteLLM's store_mcp_user_credential: database, authorization, the BYOK flag, the user id, then the write
async fn store_byok<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    request: &MCPUserCredentialRequest,
) -> Result<MCPUserCredentialResponse, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    ensure_database(state)?;
    let server = authorized_server(state, auth, server_id).await?;
    if !server.is_byok.0 {
        return Err(UserCredentialRouteError::Refusal(HttpRefusal::new(
            StatusCode::BAD_REQUEST,
            BYOK_NOT_SUPPORTED,
        )));
    }
    let user_id = caller_user_id(auth).map_err(UserCredentialRouteError::Refusal)?;
    if !request.save {
        return Ok(MCPUserCredentialResponse {
            server_id: server_id.to_owned(),
            has_credential: false,
        });
    }
    state
        .store
        .store_byok(&user_id, server_id, &request.credential)
        .await?;
    state.byok.invalidate(&user_id, server_id).await?;
    Ok(MCPUserCredentialResponse {
        server_id: server_id.to_owned(),
        has_credential: true,
    })
}

// LiteLLM's delete_mcp_user_credential: database, the target user, the delete whatever the row holds
async fn delete_byok<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    requested: Option<&str>,
) -> Result<MCPUserCredentialResponse, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    ensure_database(state)?;
    // ast-grep-ignore: no-long-names - B4717 names the guard and its definition carries the same ignore
    let target = resolve_credential_target_user_id(auth, requested)
        .map_err(HttpRefusal::from_target)
        .map_err(UserCredentialRouteError::Refusal)?;
    state.store.delete(&target, server_id).await?;
    state.byok.invalidate(&target, server_id).await?;
    Ok(MCPUserCredentialResponse {
        server_id: server_id.to_owned(),
        has_credential: false,
    })
}
