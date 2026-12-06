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
use super::super::types::{
    CreateJwtMappingRequest, DeleteJwtMappingRequest, UpdateJwtMappingRequest, create_request,
    delete_request, update_request,
};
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
        CREATE_PATH => {
            let fields = match decode_body(&body) {
                Ok(fields) => fields,
                Err(issues) => return validation(issues),
            };
            let request: CreateJwtMappingRequest = match create_request(&fields) {
                Ok(request) => request,
                Err(error) => return validation(vec![field_issue(&error)]),
            };
            let caller = match caller_auth(&context) {
                Ok(caller) => caller,
                Err(failure) => return detail(failure),
            };
            match create_mapping(state.as_ref(), &caller, &request).await {
                Ok(response) => Json(response).into_response(),
                Err(failure) => detail(failure),
            }
        }
        UPDATE_PATH => {
            let fields = match decode_body(&body) {
                Ok(fields) => fields,
                Err(issues) => return validation(issues),
            };
            let request: UpdateJwtMappingRequest = match update_request(&fields) {
                Ok(request) => request,
                Err(error) => return validation(vec![field_issue(&error)]),
            };
            let caller = match caller_auth(&context) {
                Ok(caller) => caller,
                Err(failure) => return detail(failure),
            };
            match update_mapping(state.as_ref(), &caller, &request).await {
                Ok(response) => Json(response).into_response(),
                Err(failure) => detail(failure),
            }
        }
        DELETE_PATH => {
            let fields = match decode_body(&body) {
                Ok(fields) => fields,
                Err(issues) => return validation(issues),
            };
            let request: DeleteJwtMappingRequest = match delete_request(&fields) {
                Ok(request) => request,
                Err(error) => return validation(vec![field_issue(&error)]),
            };
            let caller = match caller_auth(&context) {
                Ok(caller) => caller,
                Err(failure) => return detail(failure),
            };
            match delete_mapping(state.as_ref(), &caller, &request).await {
                Ok(response) => Json(response).into_response(),
                Err(failure) => detail(failure),
            }
        }
        LIST_PATH => {
            let pairs = query_pairs(raw.as_deref());
            let pagination = match pagination(&pairs) {
                Ok(pagination) => pagination,
                Err(issues) => return validation(issues),
            };
            let caller = match caller_auth(&context) {
                Ok(caller) => caller,
                Err(failure) => return detail(failure),
            };
            match list_mappings(state.as_ref(), &caller, pagination.page, pagination.size).await {
                Ok(response) => Json(response).into_response(),
                Err(failure) => detail(failure),
            }
        }
        INFO_PATH => {
            let pairs = query_pairs(raw.as_deref());
            let Some(id) = pairs.get("id").cloned() else {
                return validation(vec![ValidationIssue {
                    kind: "missing",
                    loc: vec!["query".to_owned(), "id".to_owned()],
                    message: "Field required".to_owned(),
                }]);
            };
            let caller = match caller_auth(&context) {
                Ok(caller) => caller,
                Err(failure) => return detail(failure),
            };
            match info_mapping(state.as_ref(), &caller, &id).await {
                Ok(response) => Json(response).into_response(),
                Err(failure) => detail(failure),
            }
        }
        _ => detail(failure(StatusCode::NOT_FOUND, NOT_FOUND_DETAIL)),
    }
}
