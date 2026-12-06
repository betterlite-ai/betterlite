use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;
use betterlite_server_management::model_group_budget::budget::BudgetClock;
use betterlite_server_management::model_group_budget::errors::{
    BudgetFailureBody, BudgetRouteError,
};
use betterlite_server_management::model_group_budget::handlers::{
    BudgetActor, clear_budget, read_budget, set_budget,
};
use betterlite_server_management::model_group_budget::postgres::PostgresSharedBudgets;
use betterlite_server_management::model_group_budget::request::decode_access_group_budget;
use betterlite_server_management::model_group_data::errors::HttpFailure;
use betterlite_server_management::model_group_data::ports::ModelAccessGroupCache;
use betterlite_server_management::model_group_data::store::PostgresGroupData;

const BUDGET_PATH: &str = "/access_group/{access_group}/budget";
const DATABASE_NOT_CONNECTED: &str = "Database not connected.";

struct BudgetRouteState {
    store: Option<Arc<PostgresStore>>,
    settings: BudgetResetSettings,
    timezones: TimeZoneDatabase,
}

// _evict_model_access_group_cache_keys has no cache to reach until the access-group auth cache is wired
struct UnwiredModelAccessGroupCache;

impl ModelAccessGroupCache for UnwiredModelAccessGroupCache {
    async fn evict_group_cache_keys(&self, _cache_keys: &[String]) {}
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let shared = Arc::new(BudgetRouteState {
        store: cli_writer_store(state),
        settings: state.config.sections.budget_reset.clone(),
        timezones: TimeZoneDatabase::from_env(),
    });
    Router::new()
        .route(BUDGET_PATH, get(read).put(set).delete(clear))
        .with_state(shared)
}

// GET checks the key, the database, then the group's existence before reading its joined row
async fn read(
    State(state): State<Arc<BudgetRouteState>>,
    caller: Option<Extension<AuthContext>>,
    Path(access_group): Path<String>,
) -> Response {
    let Some(_caller) = caller else {
        return unauthenticated();
    };
    let Some(store) = state.store.clone() else {
        return failure(database_missing());
    };
    let availability = Availability::default();
    let database = PostgresGroupData {
        client: Some(client(&store, &availability)),
    };
    match read_budget(&database, &access_group).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => failure(error),
    }
}

// PUT checks the key, parses the body, checks the database, then runs the guard order and the writes
async fn set(
    State(state): State<Arc<BudgetRouteState>>,
    caller: Option<Extension<AuthContext>>,
    Path(access_group): Path<String>,
    body: Bytes,
) -> Response {
    let Some(caller) = caller else {
        return unauthenticated();
    };
    let request = match decode_access_group_budget(&body) {
        Ok(request) => request,
        Err(error) => return failure(error),
    };
    let Some(store) = state.store.clone() else {
        return failure(database_missing());
    };
    let availability = Availability::default();
    let database = PostgresGroupData {
        client: Some(client(&store, &availability)),
    };
    let writes = PostgresSharedBudgets::new(Arc::clone(&store));
    let cache = UnwiredModelAccessGroupCache;
    let user_id = caller.principal.user.as_ref().map(|user| user.id.as_str());
    let actor = BudgetActor {
        user_id,
        admin_name: LITELLM_PROXY_ADMIN_NAME,
    };
    let clock = BudgetClock {
        now: Utc::now(),
        reset: &state.settings,
        database: &state.timezones,
    };
    let outcome = set_budget(
        &database,
        &writes,
        &cache,
        &access_group,
        &request,
        &actor,
        clock,
    )
    .await;
    match outcome {
        Ok(body) => Json(body).into_response(),
        Err(error) => failure(error),
    }
}

// DELETE checks the key, the database, then the group's existence before dropping the linking row
async fn clear(
    State(state): State<Arc<BudgetRouteState>>,
    caller: Option<Extension<AuthContext>>,
    Path(access_group): Path<String>,
) -> Response {
    let Some(_caller) = caller else {
        return unauthenticated();
    };
    let Some(store) = state.store.clone() else {
        return failure(database_missing());
    };
    let availability = Availability::default();
    let database = PostgresGroupData {
        client: Some(client(&store, &availability)),
    };
    let cache = UnwiredModelAccessGroupCache;
    match clear_budget(&database, &cache, &access_group).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => failure(error),
    }
}

fn client<'store>(
    store: &'store Arc<PostgresStore>,
    availability: &'store Availability,
) -> PrismaClient<'store> {
    PrismaClient {
        writer: store.as_ref(),
        reader: store.as_ref(),
        availability,
    }
}

fn database_missing() -> BudgetRouteError {
    BudgetRouteError::Http(HttpFailure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: DATABASE_NOT_CONNECTED.to_owned(),
    })
}

fn failure(error: BudgetRouteError) -> Response {
    let status = error.status();
    let body: BudgetFailureBody = error.into_body();
    (status, Json(body)).into_response()
}
