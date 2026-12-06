use std::slice::from_ref;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{post, put};
use betterlite_models::decisions::Json as RequestJson;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::caller_identity;
use serde::Serialize;

use crate::access_group_read::database::AccessGroupReadDatabase;
use crate::access_group_read::error::AccessGroupReadError;
use crate::access_group_read::guard::require_proxy_admin;
use crate::access_group_read::names::GroupDisplayNames;
use crate::access_group_read::protocols::records::AccessGroupRecord;
use crate::access_group_read::responses::responses_for;
use crate::access_group_read::types::{
    AccessGroupCreateRequest, AccessGroupRequestError, AccessGroupUpdateRequest,
};

use super::database::AccessGroupWriteDatabase;
use super::error::{AccessGroupWriteError, create_response, delete_response};

pub const LIST_PATH: &str = "/v1/access_group";
pub const UNIFIED_LIST_PATH: &str = "/v1/unified_access_group";
pub const GROUP_PATH: &str = "/v1/access_group/{access_group_id}";
pub const UNIFIED_GROUP_PATH: &str = "/v1/unified_access_group/{access_group_id}";

pub struct AccessGroupWriteState<Database, Names> {
    pub database: Option<Database>,
    pub names: Names,
}

// POST on the collection and PUT/DELETE on the member, under both path families
pub fn routes<Database, Names>(state: Arc<AccessGroupWriteState<Database, Names>>) -> Router
where
    Database: AccessGroupWriteDatabase + AccessGroupReadDatabase + 'static,
    Names: GroupDisplayNames + 'static,
{
    Router::new()
        .route(LIST_PATH, post(write_group::<Database, Names>))
        .route(UNIFIED_LIST_PATH, post(write_group::<Database, Names>))
        .route(
            GROUP_PATH,
            put(write_group::<Database, Names>).delete(delete_group::<Database, Names>),
        )
        .route(
            UNIFIED_GROUP_PATH,
            put(write_group::<Database, Names>).delete(delete_group::<Database, Names>),
        )
        .with_state(state)
}

// The proxy_admin check comes first and the database handle second, neither inside the handler's own catch
fn admitted<'state, Database, Names>(
    state: &'state AccessGroupWriteState<Database, Names>,
    caller: Option<Extension<AuthContext>>,
) -> Result<(&'state Database, AuthContext), Box<Response>> {
    let Some(Extension(context)) = caller else {
        return Err(Box::new(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        ));
    };
    if let Err(error) = require_proxy_admin(&context.principal) {
        return Err(Box::new(error.into_response()));
    }
    let Some(database) = state.database.as_ref() else {
        return Err(Box::new(
            AccessGroupReadError::DatabaseNotConnected.into_response(),
        ));
    };
    Ok((database, context))
}

// LiteLLM's user_api_key_dict.user_id: the key's user id, else the principal's user record
fn actor_of(context: &AuthContext) -> Result<Option<String>, AccessGroupWriteError> {
    caller_identity(&context.principal)
        .map(|identity| identity.user_id)
        .map_err(|error| AccessGroupWriteError::internal(error.to_string()))
}

#[derive(Serialize)]
struct MessageBody {
    detail: String,
}

fn unprocessable(message: String) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(MessageBody { detail: message }),
    )
        .into_response()
}

fn decode_update(body: &[u8]) -> Result<AccessGroupUpdateRequest, Box<Response>> {
    let value: RequestJson =
        serde_json::from_slice(body).map_err(|error| Box::new(unprocessable(error.to_string())))?;
    AccessGroupUpdateRequest::from_value(&value)
        .map_err(|error: AccessGroupRequestError| Box::new(unprocessable(error.to_string())))
}

async fn respond_with_record<Database, Names>(
    database: &Database,
    names: &Names,
    record: AccessGroupRecord,
    status: StatusCode,
) -> Response
where
    Database: AccessGroupReadDatabase + ?Sized,
    Names: GroupDisplayNames + ?Sized,
{
    let mut responses = match responses_for(database, names, from_ref(&record)).await {
        Ok(responses) => responses,
        Err(error) => return error.into_response(),
    };
    let Some(response) = responses.pop() else {
        return AccessGroupReadError::MissingResponse.into_response();
    };
    (status, Json(response)).into_response()
}

// POST with no id creates and PUT with one updates; LiteLLM's paths pick the same split
async fn write_group<Database, Names>(
    State(state): State<Arc<AccessGroupWriteState<Database, Names>>>,
    caller: Option<Extension<AuthContext>>,
    access_group_id: Option<Path<String>>,
    body: Bytes,
) -> Response
where
    Database: AccessGroupWriteDatabase + AccessGroupReadDatabase + 'static,
    Names: GroupDisplayNames + 'static,
{
    let (database, context) = match admitted(&state, caller) {
        Ok((database, context)) => (database, context),
        Err(response) => return *response,
    };
    match access_group_id {
        Some(Path(group_id)) => {
            let request = match decode_update(&body) {
                Ok(request) => request,
                Err(response) => return *response,
            };
            let actor = match actor_of(&context) {
                Ok(actor) => actor,
                Err(error) => return create_response(error),
            };
            let record = match database.update(&group_id, &request, actor).await {
                Ok(record) => record,
                Err(error) => return create_response(error),
            };
            respond_with_record(database, &state.names, record, StatusCode::OK).await
        }
        None => {
            let request: AccessGroupCreateRequest = match serde_json::from_slice(&body) {
                Ok(request) => request,
                Err(error) => return unprocessable(error.to_string()),
            };
            let actor = match actor_of(&context) {
                Ok(actor) => actor,
                Err(error) => return create_response(error),
            };
            let record = match database.create(&request, actor).await {
                Ok(record) => record,
                Err(error) => return create_response(error),
            };
            respond_with_record(database, &state.names, record, StatusCode::CREATED).await
        }
    }
}

async fn delete_group<Database, Names>(
    State(state): State<Arc<AccessGroupWriteState<Database, Names>>>,
    caller: Option<Extension<AuthContext>>,
    Path(access_group_id): Path<String>,
) -> Response
where
    Database: AccessGroupWriteDatabase + AccessGroupReadDatabase + 'static,
    Names: GroupDisplayNames + 'static,
{
    let database = match admitted(&state, caller) {
        Ok((database, _)) => database,
        Err(response) => return *response,
    };
    match database.delete(&access_group_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => delete_response(error, &access_group_id),
    }
}
