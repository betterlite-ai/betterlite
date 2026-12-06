use std::slice::from_ref;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_server_base::auth_context::AuthContext;

use super::database::AccessGroupReadDatabase;
use super::error::AccessGroupReadError;
use super::guard::require_admin_view;
use super::names::GroupDisplayNames;
use super::responses::responses_for;

pub const LIST_PATH: &str = "/v1/access_group";
pub const UNIFIED_LIST_PATH: &str = "/v1/unified_access_group";
pub const GET_PATH: &str = "/v1/access_group/{access_group_id}";
pub const UNIFIED_GET_PATH: &str = "/v1/unified_access_group/{access_group_id}";

pub struct AccessGroupReadState<Database, Names> {
    pub database: Option<Database>,
    pub names: Names,
}

// The two handlers under both path families; the auth stage owns the caller, the app owns the mount
pub fn routes<Database, Names>(state: Arc<AccessGroupReadState<Database, Names>>) -> Router
where
    Database: AccessGroupReadDatabase + 'static,
    Names: GroupDisplayNames + 'static,
{
    Router::new()
        .route(LIST_PATH, get(list_groups::<Database, Names>))
        .route(UNIFIED_LIST_PATH, get(list_groups::<Database, Names>))
        .route(GET_PATH, get(get_group::<Database, Names>))
        .route(UNIFIED_GET_PATH, get(get_group::<Database, Names>))
        .with_state(state)
}

// The role check comes before the database handle, so a refused caller never learns whether one exists
fn admitted<Database, Names>(
    state: &AccessGroupReadState<Database, Names>,
    caller: Option<Extension<AuthContext>>,
) -> Result<&Database, Box<Response>>
where
    Database: AccessGroupReadDatabase + 'static,
{
    let Some(Extension(context)) = caller else {
        return Err(Box::new(
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
        ));
    };
    if let Err(error) = require_admin_view(&context.principal) {
        return Err(Box::new(error.into_response()));
    }
    state.database.as_ref().map_or_else(
        || {
            Err(Box::new(
                AccessGroupReadError::DatabaseNotConnected.into_response(),
            ))
        },
        Ok,
    )
}

async fn list_groups<Database, Names>(
    State(state): State<Arc<AccessGroupReadState<Database, Names>>>,
    caller: Option<Extension<AuthContext>>,
) -> Response
where
    Database: AccessGroupReadDatabase + 'static,
    Names: GroupDisplayNames + 'static,
{
    let database = match admitted(&state, caller) {
        Ok(database) => database,
        Err(response) => return *response,
    };
    let records = match database.list_newest_first().await {
        Ok(records) => records,
        Err(error) => return AccessGroupReadError::Store(error).into_response(),
    };
    match responses_for(database, &state.names, &records).await {
        Ok(responses) => Json(responses).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn get_group<Database, Names>(
    State(state): State<Arc<AccessGroupReadState<Database, Names>>>,
    caller: Option<Extension<AuthContext>>,
    Path(access_group_id): Path<String>,
) -> Response
where
    Database: AccessGroupReadDatabase + 'static,
    Names: GroupDisplayNames + 'static,
{
    let database = match admitted(&state, caller) {
        Ok(database) => database,
        Err(response) => return *response,
    };
    let record = match database.find_by_id(&access_group_id).await {
        Ok(record) => record,
        Err(error) => return AccessGroupReadError::Store(error).into_response(),
    };
    let Some(found) = record else {
        return AccessGroupReadError::NotFound { access_group_id }.into_response();
    };
    let mut responses = match responses_for(database, &state.names, from_ref(&found)).await {
        Ok(responses) => responses,
        Err(error) => return error.into_response(),
    };
    let Some(response) = responses.pop() else {
        return AccessGroupReadError::MissingResponse.into_response();
    };
    Json(response).into_response()
}
