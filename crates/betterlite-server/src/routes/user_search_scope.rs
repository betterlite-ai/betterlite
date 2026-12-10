use std::sync::Arc;

use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::key_info::access_support::team_lookup;
use betterlite_server_management::ui_settings_state::repository::DatabaseUiSettingsRepository;
use betterlite_server_management::user_search_scope::answer::{SearchResponse, answer};
use betterlite_server_management::user_search_scope::error::UserSearchError;
use betterlite_server_management::user_search_scope::postgres::{
    CachedScopeSettings, LookupScopeTeams, LookupScopeUsers, PostgresScopeSearch,
};
use betterlite_server_management::user_search_scope::{SearchDeps, SearchParams, ui_search};
use tokio_util::task::TaskTracker;

use self::query::decode_query;
use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::routing::routing_value_store::wall_clock;
use crate::state::ServerState;

mod query;

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

struct UserSearchState {
    store: Option<Arc<PostgresStore>>,
    users: Option<Arc<UserLookup>>,
    cache: DualCache<LocalMemoryOps>,
    deadline_seconds: f64,
}

// the route registers once; the UI settings tier it needs is built before the endpoint is mounted
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let Some(cache) = settings_cache() else {
        tracing::error!(
            "the UI settings cache tier cannot be built, so GET /user/filter/ui is not mounted"
        );
        return Router::new();
    };
    Router::new()
        .route("/user/filter/ui", get(search_route))
        .with_state(Arc::new(UserSearchState {
            store: cli_writer_store(state),
            users: state.auth_key_validation.user_lookup(state, None),
            cache,
            deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        }))
}

#[cfg_attr(test, mutants::skip)]
fn settings_cache() -> Option<DualCache<LocalMemoryOps>> {
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?;
    Some(DualCache::new(Arc::new(memory), None, dual_settings()))
}

#[cfg_attr(test, mutants::skip)]
const fn dual_settings() -> DualCacheSettings {
    DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}

// FastAPI resolves the auth dependency (401), then binds the query (422), then runs the body
#[cfg_attr(test, mutants::skip)]
async fn search_route(
    State(state): State<Arc<UserSearchState>>,
    caller: Option<Extension<AuthContext>>,
    tasks: Option<Extension<TaskTracker>>,
    RawQuery(raw): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let params = match decode_query(raw.as_deref()) {
        Ok(params) => params,
        Err(body) => return (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response(),
    };
    let tracker = tasks.map_or_else(TaskTracker::new, |Extension(tasks)| tasks);
    let response = search(&state, &context.principal, &params, tracker).await;
    render(response)
}

// ui_view_users' body: the missing-database reject before the try block, then one scoped page read
#[cfg_attr(test, mutants::skip)]
async fn search(
    state: &UserSearchState,
    principal: &Principal,
    params: &SearchParams,
    tasks: TaskTracker,
) -> SearchResponse {
    let Some(store) = state.store.as_deref() else {
        return answer(Err(UserSearchError::DatabaseNotConnected));
    };
    let availability = Availability::default();
    let repository = DatabaseUiSettingsRepository {
        store,
        availability: &availability,
    };
    let settings = CachedScopeSettings {
        cache: &state.cache,
        repository: Some(&repository),
    };
    let users = LookupScopeUsers {
        lookup: state.users.as_deref(),
    };
    let team = team_lookup(store, state.deadline_seconds, tasks);
    let team_scope = LookupScopeTeams {
        lookup: Some(&team),
    };
    let database = PostgresScopeSearch { store: Some(store) };
    let deps = SearchDeps {
        database_connected: true,
        settings: &settings,
        users: &users,
        teams: &team_scope,
        search: &database,
    };
    answer(ui_search(&deps, principal, params).await)
}

// the two HTTPException branches keep their detail objects; the outage carries B1217's ProxyException
#[cfg_attr(test, mutants::skip)]
fn render(response: SearchResponse) -> Response {
    (
        StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(response.body),
    )
        .into_response()
}
