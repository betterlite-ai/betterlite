mod tests;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_error::envelope::DetailBody;
use betterlite_server_management::model_group_read::info::get_access_group_info;
use betterlite_server_management::model_group_read::list::list_access_groups;
use serde::Serialize;

use crate::model_group_data::errors::HttpFailure;
use crate::model_group_data::store::PostgresGroupData;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

const LIST_PATH: &str = "/access_group/list";
const INFO_PATH: &str = "/access_group/{access_group}/info";

// The proxy's routed stores, borrowed per request, so a pod without a database answers the 500 before any query.
struct GroupReadState {
    stores: Option<RoutedStores>,
}

impl GroupReadState {
    fn database(&self) -> Option<PostgresGroupData<'_>> {
        let stores = self.stores.as_ref()?;
        Some(PostgresGroupData {
            client: Some(stores.client()),
        })
    }
}

#[derive(Serialize)]
struct ErrorDetail<'message> {
    error: &'message str,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let read = Arc::new(GroupReadState {
        stores: routed_stores(state),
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
        Json(DetailBody {
            detail: ErrorDetail {
                error: &failure.message,
            },
        }),
    )
        .into_response()
}
