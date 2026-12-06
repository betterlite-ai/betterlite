mod tests;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::model_group_read::info::get_access_group_info;
use betterlite_server_management::model_group_read::list::list_access_groups;
use serde::Serialize;

use crate::app::spend::cli_writer_store;
use crate::model_group_data::errors::HttpFailure;
use crate::model_group_data::store::PostgresGroupData;
use crate::state::ServerState;

const LIST_PATH: &str = "/access_group/list";
const INFO_PATH: &str = "/access_group/{access_group}/info";

// The proxy's writer pool, borrowed per request, so a pod without a database answers the 500 before any query.
struct GroupReadState {
    store: Option<Arc<PostgresStore>>,
    availability: Availability,
}

impl GroupReadState {
    fn database(&self) -> Option<PostgresGroupData<'_>> {
        let store = self.store.as_deref()?;
        Some(PostgresGroupData {
            client: Some(PrismaClient {
                writer: store,
                reader: store,
                availability: &self.availability,
            }),
        })
    }
}

#[derive(Serialize)]
struct ErrorDetail<'message> {
    error: &'message str,
}

#[derive(Serialize)]
struct ErrorBody<'message> {
    detail: ErrorDetail<'message>,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let read = Arc::new(GroupReadState {
        store: cli_writer_store(state),
        availability: Availability::default(),
    });
    Router::new()
        .route(LIST_PATH, get(list_route))
        .route(INFO_PATH, get(info_route))
        .with_state(read)
}

async fn list_route(State(state): State<Arc<GroupReadState>>) -> Response {
    match list_access_groups(state.database().as_ref()).await {
        Ok(body) => Json(body).into_response(),
        Err(failure) => failure_response(&failure),
    }
}

async fn info_route(
    State(state): State<Arc<GroupReadState>>,
    Path(access_group): Path<String>,
) -> Response {
    match get_access_group_info(state.database().as_ref(), &access_group).await {
        Ok(body) => Json(body).into_response(),
        Err(failure) => failure_response(&failure),
    }
}

// FastAPI's HTTPException answer: the status plus {"detail": {"error": message}}.
fn failure_response(failure: &HttpFailure) -> Response {
    (
        failure.status,
        Json(ErrorBody {
            detail: ErrorDetail {
                error: &failure.message,
            },
        }),
    )
        .into_response()
}
