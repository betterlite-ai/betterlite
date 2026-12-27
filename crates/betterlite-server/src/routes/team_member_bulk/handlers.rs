use std::future::{Future, ready};
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, FromRequestParts, State};
use axum::http::Uri;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_management::team_member_bulk::bulk_add::BulkTeamMemberAdd;
use betterlite_server_management::team_member_bulk::bulk_permissions::BulkTeamMemberPermissions;
use betterlite_server_management::team_member_writes::error::{InternalFailure, MemberWriteError};
use betterlite_server_management::team_request_contracts::bulk_add::BulkTeamMemberAddRequest;
use betterlite_server_management::team_request_contracts::permissions::{
    BulkPermissionUpdateRequest, PermissionUpdateRequest,
};

use super::respond::{missing_query, respond_error};
use super::{
    BULK_ADD_FUNCTION, BULK_ADD_PATH, BulkState, PERMISSIONS_BULK_FUNCTION,
    PERMISSIONS_LIST_FUNCTION, body_request, managed, source_key_of, team_id_query,
    team_permissions,
};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::default_management_auth;

// B052 resolves the caller before a handler runs: the source key the wrapper sees, and the auth the services check.
pub(super) struct Caller {
    source: Option<UserAPIKeyAuth>,
    auth: UserAPIKeyAuth,
}

impl<S> FromRequestParts<S> for Caller
where
    S: Send + Sync,
{
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let caller = parts
            .extensions
            .get::<AuthContext>()
            .cloned()
            .map(Extension);
        let token = parts
            .extensions
            .get::<UserAPIKeyAuth>()
            .cloned()
            .map(Extension);
        ready(route_caller(caller, token).map_err(|response| *response))
    }
}

pub(super) fn route_caller(
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
) -> Result<Caller, Box<Response>> {
    let Some(source_key) = source_key_of(caller, token) else {
        return Err(Box::new(unauthenticated()));
    };
    let source = source_key.0;
    let auth = default_management_auth(source.as_ref()).map_err(|error| {
        let failure = MemberWriteError::Internal(InternalFailure::from(error));
        Box::new(respond_error(&failure))
    })?;
    Ok(Caller { source, auth })
}

// The two bulk POST routes differ only in which request they decode and which service they hand the wrapper.
enum BodyKind {
    Add,
    BulkPermissions,
}

// bulk_member_add and permissions_bulk_update are mounted together, so the registered path names the body kind.
pub(super) async fn bulk_post(
    State(state): State<Arc<BulkState>>,
    caller: Caller,
    uri: Uri,
    body: Bytes,
) -> Response {
    if uri.path() == BULK_ADD_PATH {
        run_body(&state, &caller, BodyKind::Add, &body).await
    } else {
        run_body(&state, &caller, BodyKind::BulkPermissions, &body).await
    }
}

pub(super) async fn permissions_list(
    State(state): State<Arc<BulkState>>,
    caller: Caller,
    uri: Uri,
) -> Response {
    let Some(team_id) = team_id_query(&uri) else {
        return missing_query();
    };
    // team_member_permissions reads default_internal_user_params.available_teams per call, which a stored row sets
    let defaults = state.defaults.users();
    let service = team_permissions(&state, &defaults.available_teams);
    let source = caller.source.as_ref();
    let work = service.read(&team_id, &caller.auth);
    managed(PERMISSIONS_LIST_FUNCTION, source, &caller.auth, work).await
}

// update_team_member_permissions is the one route without management_endpoint_wrapper.
pub(super) async fn permissions_update(
    State(state): State<Arc<BulkState>>,
    caller: Caller,
    body: Bytes,
) -> Response {
    let request = match body_request::<PermissionUpdateRequest>(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let defaults = state.defaults.users();
    let team = match team_permissions(&state, &defaults.available_teams)
        .update(&request, &caller.auth)
        .await
    {
        Ok(team) => team,
        Err(error) => return respond_error(&error),
    };
    Json(team).into_response()
}

async fn run_body(state: &BulkState, caller: &Caller, kind: BodyKind, body: &[u8]) -> Response {
    match kind {
        BodyKind::Add => {
            let request = match body_request::<BulkTeamMemberAddRequest>(body) {
                Ok(request) => request,
                Err(response) => return *response,
            };
            let service = BulkTeamMemberAdd {
                member_add: state.member_add.as_deref(),
            };
            let source = caller.source.as_ref();
            let work = service.run(&request, &caller.auth);
            managed(BULK_ADD_FUNCTION, source, &caller.auth, work).await
        }
        BodyKind::BulkPermissions => {
            let request = match body_request::<BulkPermissionUpdateRequest>(body) {
                Ok(request) => request,
                Err(response) => return *response,
            };
            let service = BulkTeamMemberPermissions {
                tables: state.tables.as_deref(),
            };
            let source = caller.source.as_ref();
            let work = service.run(&request, &caller.auth);
            managed(PERMISSIONS_BULK_FUNCTION, source, &caller.auth, work).await
        }
    }
}
