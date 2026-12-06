use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, RawQuery, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::auth_context::AuthContext;
use serde::Serialize;

use super::super::error::JwtMappingFailure;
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

#[derive(Clone, Copy)]
enum WriteRoute {
    Create,
    Update,
    Delete,
}

enum ParsedWrite {
    Create(CreateJwtMappingRequest),
    Update(UpdateJwtMappingRequest),
    Delete(DeleteJwtMappingRequest),
}

enum ReadRoute {
    List,
    Info,
}

pub(super) async fn handle(
    State(state): State<Arc<JwtMappingState>>,
    Extension(context): Extension<AuthContext>,
    uri: Uri,
    RawQuery(raw): RawQuery,
    body: Bytes,
) -> Response {
    match uri.path() {
        CREATE_PATH => post_route(state.as_ref(), &context, &body, WriteRoute::Create).await,
        UPDATE_PATH => post_route(state.as_ref(), &context, &body, WriteRoute::Update).await,
        DELETE_PATH => post_route(state.as_ref(), &context, &body, WriteRoute::Delete).await,
        LIST_PATH => get_route(state.as_ref(), &context, raw.as_deref(), ReadRoute::List).await,
        INFO_PATH => get_route(state.as_ref(), &context, raw.as_deref(), ReadRoute::Info).await,
        _ => detail(failure(StatusCode::NOT_FOUND, NOT_FOUND_DETAIL)),
    }
}

async fn post_route(
    state: &JwtMappingState,
    context: &AuthContext,
    body: &[u8],
    route: WriteRoute,
) -> Response {
    let fields = match decode_body(body) {
        Ok(fields) => fields,
        Err(issues) => return validation(issues),
    };
    let parsed = match parse_write(route, &fields) {
        Ok(parsed) => parsed,
        Err(issues) => return validation(issues),
    };
    let caller = match authenticated(context) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    match parsed {
        ParsedWrite::Create(request) => respond(create_mapping(state, &caller, &request).await),
        ParsedWrite::Update(request) => respond(update_mapping(state, &caller, &request).await),
        ParsedWrite::Delete(request) => respond(delete_mapping(state, &caller, &request).await),
    }
}

async fn get_route(
    state: &JwtMappingState,
    context: &AuthContext,
    raw: Option<&str>,
    route: ReadRoute,
) -> Response {
    let pairs = query_pairs(raw);
    match route {
        ReadRoute::List => {
            let paging = match pagination(&pairs) {
                Ok(paging) => paging,
                Err(issues) => return validation(issues),
            };
            let caller = match authenticated(context) {
                Ok(caller) => caller,
                Err(response) => return response,
            };
            respond(list_mappings(state, &caller, paging.page, paging.size).await)
        }
        ReadRoute::Info => {
            let Some(id) = pairs.get("id").cloned() else {
                return validation(vec![ValidationIssue {
                    kind: "missing",
                    loc: vec!["query".to_owned(), "id".to_owned()],
                    message: "Field required".to_owned(),
                }]);
            };
            let caller = match authenticated(context) {
                Ok(caller) => caller,
                Err(response) => return response,
            };
            respond(info_mapping(state, &caller, &id).await)
        }
    }
}

fn parse_write(
    route: WriteRoute,
    fields: &BTreeMap<String, JsonData>,
) -> Result<ParsedWrite, Vec<ValidationIssue>> {
    match route {
        WriteRoute::Create => create_request(fields)
            .map(ParsedWrite::Create)
            .map_err(|error| vec![field_issue(&error)]),
        WriteRoute::Update => update_request(fields)
            .map(ParsedWrite::Update)
            .map_err(|error| vec![field_issue(&error)]),
        WriteRoute::Delete => delete_request(fields)
            .map(ParsedWrite::Delete)
            .map_err(|error| vec![field_issue(&error)]),
    }
}

fn authenticated(context: &AuthContext) -> Result<UserAPIKeyAuth, Response> {
    caller_auth(context).map_err(detail)
}

fn respond<T: Serialize>(result: Result<T, JwtMappingFailure>) -> Response {
    match result {
        Ok(response) => Json(response).into_response(),
        Err(failure) => detail(failure),
    }
}
