use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_db::postgres_store::session::PostgresStore;
use serde::Serialize;

use super::directory;
use super::error::{ScimDirectoryError, directory_failure, query_failure};
use super::query::decode_scim_list_query;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;
use betterlite_server_management::scim_projections::content_type::set_scim_content_type;
use betterlite_server_management::scim_projections::error::ProjectionError;

#[derive(Clone, Copy)]
pub(super) enum Directory {
    Users,
    Groups,
}

#[derive(Clone)]
pub(super) struct ScimDirectoryState {
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) directory: Directory,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let users = Router::new()
        .route("/scim/v2/Users", get(directory_read))
        .route("/scim/v2/Users/{user_id}", get(directory_read))
        .with_state(ScimDirectoryState {
            store: state.shared.db.clone(),
            directory: Directory::Users,
        });
    let groups = Router::new()
        .route("/scim/v2/Groups", get(directory_read))
        .route("/scim/v2/Groups/{group_id}", get(directory_read))
        .with_state(ScimDirectoryState {
            store: state.shared.db.clone(),
            directory: Directory::Groups,
        });
    users.merge(groups)
}

fn scim_response<T>(body: T) -> Response
where
    T: Serialize,
{
    let mut response = (StatusCode::OK, Json(body)).into_response();
    set_scim_content_type(&mut response);
    response
}

fn respond(result: Result<Response, ScimDirectoryError>) -> Response {
    match result {
        Ok(response) => response,
        Err(error) => directory_failure(&error),
    }
}

// one handler serves the collection and the resource URL, as axum's optional path allows and LiteLLM's router does
pub(super) async fn directory_read(
    State(state): State<ScimDirectoryState>,
    caller: Option<Extension<AuthContext>>,
    resource: Option<Path<String>>,
    RawQuery(raw): RawQuery,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    let Some(Path(resource_id)) = resource else {
        let query = match decode_scim_list_query(raw.unwrap_or_default().as_bytes()) {
            Ok(query) => query,
            Err(errors) => return query_failure(&errors),
        };
        let directory = state.directory;
        let Some(store) = state.store else {
            return directory_failure(&ScimDirectoryError::from(ProjectionError::NoDatabase));
        };
        let page = match directory {
            Directory::Users => directory::list_users(&store, &query)
                .await
                .map(scim_response),
            Directory::Groups => directory::list_groups(&store, &query)
                .await
                .map(scim_response),
        };
        return respond(page);
    };
    let directory = state.directory;
    let Some(store) = state.store else {
        return directory_failure(&ScimDirectoryError::from(ProjectionError::NoDatabase));
    };
    let found = match directory {
        Directory::Users => directory::get_user(&store, &resource_id)
            .await
            .map(scim_response),
        Directory::Groups => directory::get_group(&store, &resource_id)
            .await
            .map(scim_response),
    };
    respond(found)
}
