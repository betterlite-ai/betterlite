use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, Method};
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_user_credentials::types::StoreOAuthCredential;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::server_record::binding::BindingMode;

use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp::management_visibility::resolve_credential_target_user_id; // ast-grep-ignore: no-long-names
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::body::decode_object;
use crate::mcp_user_credential_routes::error::{HttpRefusal, RouteError, UserCredentialRouteError};
use crate::mcp_user_credential_routes::types::{
    MCPOAuthUserCredentialRequest, MCPOAuthUserCredentialStatus,
};
use betterlite_server_base::auth_context::AuthContext;

use super::{
    DELETE_OAUTH, STORE_OAUTH, authorized_server, caller_user_id, ensure_database, query_user_id,
};

// FastAPI validates the body and the user_id query before the handler, so a 422 never reaches B865's wrapper
pub(super) async fn oauth_user_credential<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    Path(server_id): Path<String>,
    (method, headers, RawQuery(raw)): (Method, HeaderMap, RawQuery),
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<MCPOAuthUserCredentialStatus>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    // on() routes only POST and DELETE here, so the final branch is the store
    let routes = &state;
    if method == Method::DELETE {
        let requested = query_user_id(raw.as_deref())?;
        return state
            .manage(caller, DELETE_OAUTH, move |auth| async move {
                delete_oauth(routes, &auth, &server_id, requested.as_deref()).await
            })
            .await
            .map(Json);
    }
    let request: MCPOAuthUserCredentialRequest = decode_object(headers.get(CONTENT_TYPE), &body)?;
    state
        .manage(caller, STORE_OAUTH, move |auth| async move {
            store_oauth(routes, &auth, &server_id, &request).await
        })
        .await
        .map(Json)
}

// LiteLLM's store_mcp_oauth_user_credential: the binding gate reads the registry record, before the user id
async fn store_oauth<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    request: &MCPOAuthUserCredentialRequest,
) -> Result<MCPOAuthUserCredentialStatus, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    ensure_database(state)?;
    let _server = authorized_server(state, auth, server_id).await?;
    let registry = state.registry.read().await;
    let enforced = registry
        .server_by_id(server_id, None)
        .and_then(|server| server.fields.oauth_identity_binding.as_ref())
        .is_some_and(|binding| binding.mode == BindingMode::Enforce);
    drop(registry);
    if enforced {
        return Err(UserCredentialRouteError::Refusal(
            HttpRefusal::binding_enforced(server_id),
        ));
    }
    let user_id = caller_user_id(auth).map_err(UserCredentialRouteError::Refusal)?;
    let stored = StoreOAuthCredential {
        user_id: &user_id,
        server_id,
        access_token: &request.access_token,
        refresh_token: request.refresh_token.as_ref(),
        expires_in: request.expires_in,
        scopes: request.scopes.as_deref(),
        skip_byok_guard: false,
        identity_binding_proof: None,
    };
    state.store.store_oauth(&stored).await?;
    state.tokens.invalidate(&user_id, server_id).await;
    let read_back = state.store.get_oauth(&user_id, server_id).await?;
    let expires_at = read_back.and_then(|payload| payload.expires_at);
    Ok(MCPOAuthUserCredentialStatus {
        server_id: server_id.to_owned(),
        has_credential: true,
        expires_at,
        is_expired: false,
        connected_at: None,
    })
}

// LiteLLM's delete_mcp_oauth_user_credential: only a row that reads back as OAuth2 is deleted
async fn delete_oauth<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    requested: Option<&str>,
) -> Result<MCPOAuthUserCredentialStatus, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    ensure_database(state)?;
    // ast-grep-ignore: no-long-names - B4717 names the guard and its definition carries the same ignore
    let target = resolve_credential_target_user_id(auth, requested)
        .map_err(|error| HttpRefusal::from_target(&error))
        .map_err(UserCredentialRouteError::Refusal)?;
    if state.store.get_oauth(&target, server_id).await?.is_some() {
        state.store.delete(&target, server_id).await?;
        state.tokens.invalidate(&target, server_id).await;
    }
    Ok(MCPOAuthUserCredentialStatus {
        server_id: server_id.to_owned(),
        has_credential: false,
        expires_at: None,
        is_expired: false,
        connected_at: None,
    })
}
