mod tests;
use crate::app::spend::cli_writer_store;
use crate::model_group_data::ports::ModelAccessGroupCache;
use crate::route_read_through::ModelReadThrough;
use crate::state::ServerState;
use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{delete, post, put};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::model_group_data::errors::HttpFailure;
use betterlite_server_management::model_group_data::store::PostgresGroupData;
use betterlite_server_management::model_group_write::create::create_model_group;
use betterlite_server_management::model_group_write::delete::delete_access_group;
use betterlite_server_management::model_group_write::failure::WriteFailure;
use betterlite_server_management::model_group_write::ports::{GroupReload, NameCheck};
use betterlite_server_management::model_group_write::types::{
    NewModelGroupRequest, UpdateModelGroupRequest,
};
use betterlite_server_management::model_group_write::update::update_access_group;
use betterlite_server_management::model_reload::cache::{
    ReconcileOutcome, ServingRouter, clear_cache,
};
use betterlite_server_management::model_reload::live_ids::live_model_ids_snapshot;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::Arc;
use tokio::sync::Mutex;
const CREATE_PATH: &str = "/access_group/new";
const UPDATE_PATH: &str = "/access_group/{access_group}/update";
const DELETE_PATH: &str = "/access_group/{access_group}/delete";
// The writer pool and reload hooks borrowed per request; the read-through is the state's slot, which is empty until the registry wiring task fills it.
struct GroupWriteState {
    store: Option<Arc<PostgresStore>>,
    availability: Availability,
    gate: Mutex<()>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
}
impl GroupWriteState {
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
    fn name_check(&self) -> NameCheck<'_> {
        NameCheck {
            // the live router reaches ServerState in a later task, and until then every served name reads as absent
            source: None,
            read_through: self.read_through.as_deref(),
        }
    }
}
// live_model_ids_snapshot and clear_cache against this pod's router, which no task wires into ServerState yet.
struct ServingReload<'state> {
    gate: &'state Mutex<()>,
}
impl GroupReload for ServingReload<'_> {
    // no router reaches ServerState yet, so an empty snapshot and an empty outcome are exactly what the stubs answer
    #[cfg_attr(test, mutants::skip)]
    fn live_model_ids(&self) -> BTreeSet<String> {
        live_model_ids_snapshot(None)
    }
    #[cfg_attr(test, mutants::skip)]
    async fn clear_cache(&self) -> ReconcileOutcome {
        let router: Option<&mut dyn ServingRouter> = None;
        clear_cache(self.gate, router, None).await
    }
}
// _auth_cache until the auth invalidation wiring task gives ServerState one: both keys are named in the debug line so the missing eviction is visible in logs.
struct AbsentAuthCache;
impl ModelAccessGroupCache for AbsentAuthCache {
    // the debug line is the whole body until the auth cache is wired, and no test sets a subscriber on this crate
    #[cfg_attr(test, mutants::skip)]
    fn evict_group_cache_keys(&self, cache_keys: &[String]) -> impl Future<Output = ()> + Send {
        tracing::debug!(
            keys = ?cache_keys,
            "Access group cache keys evicted without a local auth cache"
        );
        ready(())
    }
}
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let write = Arc::new(GroupWriteState {
        store: cli_writer_store(state),
        availability: Availability::default(),
        gate: Mutex::new(()),
        read_through: state.model_read_through.read_through.clone(),
    });
    Router::new()
        .route(CREATE_PATH, post(create_route))
        .route(UPDATE_PATH, put(update_route))
        .route(DELETE_PATH, delete(delete_route))
        .with_state(write)
}
async fn create_route(
    State(state): State<Arc<GroupWriteState>>,
    Json(request): Json<NewModelGroupRequest>,
) -> Response {
    let reload = ServingReload { gate: &state.gate };
    write_response(
        create_model_group(
            &request,
            state.database().as_ref(),
            state.name_check(),
            &reload,
        )
        .await,
    )
}
async fn update_route(
    State(state): State<Arc<GroupWriteState>>,
    Path(access_group): Path<String>,
    Json(request): Json<UpdateModelGroupRequest>,
) -> Response {
    let database = state.database();
    let names = state.name_check();
    let reload = ServingReload { gate: &state.gate };
    let result =
        update_access_group(&access_group, &request, database.as_ref(), names, &reload).await;
    write_response(result)
}
async fn delete_route(
    State(state): State<Arc<GroupWriteState>>,
    Path(access_group): Path<String>,
) -> Response {
    let reload = ServingReload { gate: &state.gate };
    let cache = AbsentAuthCache;
    write_response(
        delete_access_group(&access_group, state.database().as_ref(), &cache, &reload).await,
    )
}
fn write_response<Body>(result: Result<Body, WriteFailure>) -> Response
where
    Body: Serialize,
{
    match result {
        Ok(body) => Json(body).into_response(),
        Err(WriteFailure::Answer(failure)) => failure_response(&failure),
        Err(WriteFailure::Escaped(error)) => {
            tracing::error!(%error, "unhandled access group write failure");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
    }
}
// FastAPI's HTTPException answer: the status plus {"detail": {"error": message}}.
fn failure_response(failure: &HttpFailure) -> Response {
    let detail = BTreeMap::from([("error", failure.message.as_str())]);
    let body = BTreeMap::from([("detail", detail)]);
    (failure.status, Json(body)).into_response()
}
