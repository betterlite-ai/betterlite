use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, RawQuery, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use betterlite_server_base::auth_context::AuthContext;

use super::super::service::read::{info_mapping, list_mappings};
use super::super::service::{
    JwtMappingState, create_mapping, delete_mapping, failure, update_mapping,
};
use super::super::types::{create_request, delete_request, update_request};
use super::{
    CREATE_PATH, DELETE_PATH, INFO_PATH, LIST_PATH, NOT_FOUND_DETAIL, UPDATE_PATH, ValidationIssue,
    caller_auth, decode_body, detail, field_issue, pagination, query_pairs, validation,
};

pub(super) async fn handle(
    State(state): State<Arc<JwtMappingState>>,
    Extension(context): Extension<AuthContext>,
    uri: Uri,
    RawQuery(raw): RawQuery,
    body: Bytes,
) -> Response {
    match uri.path() {
        CREATE_PATH => create_route(state.as_ref(), &context, &body).await,
        UPDATE_PATH => update_route(state.as_ref(), &context, &body).await,
        DELETE_PATH => delete_route(state.as_ref(), &context, &body).await,
        LIST_PATH => list_route(state.as_ref(), &context, raw.as_deref()).await,
        INFO_PATH => info_route(state.as_ref(), &context, raw.as_deref()).await,
        _ => detail(failure(StatusCode::NOT_FOUND, NOT_FOUND_DETAIL)),
    }
}

async fn create_route(state: &JwtMappingState, context: &AuthContext, body: &[u8]) -> Response {
    let fields = match decode_body(body) {
        Ok(fields) => fields,
        Err(issues) => return validation(issues),
    };
    let request = match create_request(&fields) {
        Ok(request) => request,
        Err(error) => return validation(vec![field_issue(&error)]),
    };
    let caller = match caller_auth(context) {
        Ok(caller) => caller,
        Err(failure) => return detail(failure),
    };
    match create_mapping(state, &caller, &request).await {
        Ok(response) => Json(response).into_response(),
        Err(failure) => detail(failure),
    }
}

async fn update_route(state: &JwtMappingState, context: &AuthContext, body: &[u8]) -> Response {
    let fields = match decode_body(body) {
        Ok(fields) => fields,
        Err(issues) => return validation(issues),
    };
    let request = match update_request(&fields) {
        Ok(request) => request,
        Err(error) => return validation(vec![field_issue(&error)]),
    };
    let caller = match caller_auth(context) {
        Ok(caller) => caller,
        Err(failure) => return detail(failure),
    };
    match update_mapping(state, &caller, &request).await {
        Ok(response) => Json(response).into_response(),
        Err(failure) => detail(failure),
    }
}

async fn delete_route(state: &JwtMappingState, context: &AuthContext, body: &[u8]) -> Response {
    let fields = match decode_body(body) {
        Ok(fields) => fields,
        Err(issues) => return validation(issues),
    };
    let request = match delete_request(&fields) {
        Ok(request) => request,
        Err(error) => return validation(vec![field_issue(&error)]),
    };
    let caller = match caller_auth(context) {
        Ok(caller) => caller,
        Err(failure) => return detail(failure),
    };
    match delete_mapping(state, &caller, &request).await {
        Ok(response) => Json(response).into_response(),
        Err(failure) => detail(failure),
    }
}

async fn list_route(state: &JwtMappingState, context: &AuthContext, raw: Option<&str>) -> Response {
    let pairs = query_pairs(raw);
    let paging = match pagination(&pairs) {
        Ok(paging) => paging,
        Err(issues) => return validation(issues),
    };
    let caller = match caller_auth(context) {
        Ok(caller) => caller,
        Err(failure) => return detail(failure),
    };
    match list_mappings(state, &caller, paging.page, paging.size).await {
        Ok(response) => Json(response).into_response(),
        Err(failure) => detail(failure),
    }
}

async fn info_route(state: &JwtMappingState, context: &AuthContext, raw: Option<&str>) -> Response {
    let pairs = query_pairs(raw);
    let Some(id) = pairs.get("id").cloned() else {
        return validation(vec![ValidationIssue {
            kind: "missing",
            loc: vec!["query".to_owned(), "id".to_owned()],
            message: "Field required".to_owned(),
        }]);
    };
    let caller = match caller_auth(context) {
        Ok(caller) => caller,
        Err(failure) => return detail(failure),
    };
    match info_mapping(state, &caller, &id).await {
        Ok(response) => Json(response).into_response(),
        Err(failure) => detail(failure),
    }
}
