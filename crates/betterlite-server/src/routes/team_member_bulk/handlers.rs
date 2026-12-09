use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::Uri;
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
    BULK_ADD_FUNCTION, BulkState, PERMISSIONS_BULK_FUNCTION, PERMISSIONS_LIST_FUNCTION,
    body_request, managed, source_key_of, team_id_query, team_permissions,
};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::default_management_auth;

pub(super) async fn bulk_add(
    State(state): State<Arc<BulkState>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let request = match body_request::<BulkTeamMemberAddRequest>(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let source = source_key.0;
    let auth = match default_management_auth(source.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let failure = MemberWriteError::Internal(InternalFailure::from(error));
            return respond_error(&failure);
        }
    };
    let call_auth = auth.clone();
    let service = BulkTeamMemberAdd {
        member_add: state.member_add.as_deref(),
    };
    let work = async move { service.run(&request, &call_auth).await };
    managed(BULK_ADD_FUNCTION, source.as_ref(), &auth, work).await
}

pub(super) async fn permissions_list(
    State(state): State<Arc<BulkState>>,
    uri: Uri,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let Some(team_id) = team_id_query(&uri) else {
        return missing_query();
    };
    let source = source_key.0;
    let auth = match default_management_auth(source.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let failure = MemberWriteError::Internal(InternalFailure::from(error));
            return respond_error(&failure);
        }
    };
    let call_auth = auth.clone();
    let service = team_permissions(&state);
    let work = async move { service.read(&team_id, &call_auth).await };
    managed(PERMISSIONS_LIST_FUNCTION, source.as_ref(), &auth, work).await
}

// update_team_member_permissions is the one route without management_endpoint_wrapper.
pub(super) async fn permissions_update(
    State(state): State<Arc<BulkState>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let request = match body_request::<PermissionUpdateRequest>(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let source = source_key.0;
    let auth = match default_management_auth(source.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let failure = MemberWriteError::Internal(InternalFailure::from(error));
            return respond_error(&failure);
        }
    };
    let service = team_permissions(&state);
    match service.update(&request, &auth).await {
        Ok(team) => Json(team).into_response(),
        Err(error) => respond_error(&error),
    }
}

pub(super) async fn permissions_bulk_update(
    State(state): State<Arc<BulkState>>,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    let Some(source_key) = source_key_of(caller, token) else {
        return unauthenticated();
    };
    let request = match body_request::<BulkPermissionUpdateRequest>(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let source = source_key.0;
    let auth = match default_management_auth(source.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let failure = MemberWriteError::Internal(InternalFailure::from(error));
            return respond_error(&failure);
        }
    };
    let call_auth = auth.clone();
    let service = BulkTeamMemberPermissions {
        tables: state.tables.as_deref(),
    };
    let work = async move { service.run(&request, &call_auth).await };
    managed(PERMISSIONS_BULK_FUNCTION, source.as_ref(), &auth, work).await
}
