use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, Query, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::daily_activity_repository::database::PostgresDailyActivityDatabase;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::team_activity::date_range::{
    SpendByUserQuery, validate_spend_by_user,
};
use betterlite_server_management::team_activity::error::TeamActivityError;
use betterlite_server_management::team_activity::scope::{
    ApiKeyFilter, TeamDailyActivityScope, TeamScopeRequest, resolve_team_activity_scope,
};
use betterlite_server_management::team_activity::spend::team_user_spend_response;
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::pages::read::{
    DailyActivityPageRequest, PageCallbacks, get_daily_activity,
};
use betterlite_server_spend::daily_activity::recovery::repository::daily_activity_repository;
use betterlite_server_spend::daily_activity::recovery::scope::ScopeIds;
use serde::Deserialize;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

const DAILY_ACTIVITY_PATH: &str = "/team/daily/activity";
const SPEND_BY_USER_PATH: &str = "/team/spend/by_user";
const TEAM_ID_FIELD: &str = "team_id";

// the reads both handlers need: the writer pool the CLI resolved, and the user lookup B736 built
struct TeamActivityState {
    database: Option<Arc<PostgresStore>>,
    users: Option<Arc<UserLookup>>,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let routes = Arc::new(TeamActivityState {
        database: cli_writer_store(state),
        users: state.auth_key_validation.user_lookup(state, None),
    });
    Router::new()
        .route(DAILY_ACTIVITY_PATH, get(team_daily_activity))
        .route(SPEND_BY_USER_PATH, get(team_spend_by_user))
        .with_state(routes)
}

type Caller = Option<Extension<AuthContext>>;

const fn caller_auth(caller: Option<&Extension<AuthContext>>) -> Option<&UserAPIKeyAuth> {
    let Some(extension) = caller else {
        return None;
    };
    extension.0.principal.source_key.0.as_ref()
}

// FastAPI's optional query parameters: every filter and date defaults to null, page and page_size to 1 and 10
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DailyActivityQuery {
    team_ids: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
    model: Option<String>,
    #[serde(rename = "api_key")]
    api_key_hash: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
    exclude_team_ids: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SpendByUserParams {
    team_ids: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
}

async fn team_daily_activity(
    State(state): State<Arc<TeamActivityState>>,
    caller: Caller,
    Query(query): Query<DailyActivityQuery>,
) -> Result<Response, TeamActivityError> {
    let Some((auth, store, lookup)) = request_parts(caller.as_ref(), &state)? else {
        return Ok(unauthenticated());
    };
    let page = daily_page(store, lookup, auth, &query).await?;
    Ok(Json(page).into_response())
}

// the caller and the two dependencies, or None when the request carries no caller at all
fn request_parts<'state>(
    caller: Option<&'state Extension<AuthContext>>,
    state: &'state TeamActivityState,
) -> Result<
    Option<(
        &'state UserAPIKeyAuth,
        &'state PostgresStore,
        &'state UserLookup,
    )>,
    TeamActivityError,
> {
    let Some(auth) = caller_auth(caller) else {
        return Ok(None);
    };
    let (store, lookup) = database_and_lookup(state)?;
    Ok(Some((auth, store, lookup)))
}

async fn activity_scope(
    store: &PostgresStore,
    lookup: &UserLookup,
    auth: &UserAPIKeyAuth,
    request: TeamScopeRequest<'_>,
) -> Result<TeamDailyActivityScope, TeamActivityError> {
    let availability = Availability::default();
    let client = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    resolve_team_activity_scope(lookup, auth, Some(client), request).await
}

async fn daily_page(
    store: &PostgresStore,
    lookup: &UserLookup,
    auth: &UserAPIKeyAuth,
    query: &DailyActivityQuery,
) -> Result<DailySpendPage, TeamActivityError> {
    let scope = activity_scope(
        store,
        lookup,
        auth,
        TeamScopeRequest {
            team_ids: query.team_ids.as_deref(),
            exclude_team_ids: query.exclude_team_ids.as_deref(),
            api_key_hash: query.api_key_hash.as_deref(),
        },
    )
    .await?;
    let session = store
        .session()
        .await
        .map_err(|error| TeamActivityError::internal(&error))?;
    let database = PostgresDailyActivityDatabase {
        writer: &session,
        reader: None,
    };
    let repository = daily_activity_repository(
        database,
        store.clone(),
        Arc::new(SpendLogHistory::default()),
    );
    let request = daily_page_request(&scope, query);
    get_daily_activity(&repository, &request)
        .await
        .map_err(pages_error)
}

fn daily_page_request<'page>(
    scope: &'page TeamDailyActivityScope,
    query: &'page DailyActivityQuery,
) -> DailyActivityPageRequest<'page> {
    DailyActivityPageRequest {
        table: DailyActivityTable::Team,
        entity_id_field: TEAM_ID_FIELD,
        entity_id: scope
            .team_ids
            .as_ref()
            .map(|ids| ScopeIds::Many(ids.clone())),
        exclude_entity_ids: scope.exclude_team_ids.clone().unwrap_or_default(),
        start_date: query.start_date.as_deref(),
        end_date: query.end_date.as_deref(),
        model: query.model.as_deref(),
        api_key: scope.api_key_filter.as_ref().map(scope_ids),
        page: query.page.unwrap_or(1),
        page_size: query.page_size.unwrap_or(10),
        timezone_offset_minutes: None,
        include_current_utc_day: false,
        entity_metadata: Some(&scope.team_alias_metadata),
        callbacks: PageCallbacks::default(),
    }
}

async fn team_spend_by_user(
    State(state): State<Arc<TeamActivityState>>,
    caller: Caller,
    Query(query): Query<SpendByUserParams>,
) -> Result<Response, TeamActivityError> {
    let Some((auth, store, lookup)) = request_parts(caller.as_ref(), &state)? else {
        return Ok(unauthenticated());
    };
    let validated = validate_spend_by_user(SpendByUserQuery {
        team_ids: query.team_ids.as_deref(),
        start_date: query.start_date.as_deref(),
        end_date: query.end_date.as_deref(),
    })?;
    let scope = activity_scope(
        store,
        lookup,
        auth,
        TeamScopeRequest {
            team_ids: Some(validated.team_ids),
            exclude_team_ids: None,
            api_key_hash: None,
        },
    )
    .await?;
    let caller_user_id = key_identity(auth).user_id.unwrap_or_default();
    let response = team_user_spend_response(
        store,
        &scope,
        validated.start_date,
        validated.end_date,
        &caller_user_id,
    )
    .await?;
    Ok(Json(response).into_response())
}

fn database_and_lookup(
    state: &TeamActivityState,
) -> Result<(&PostgresStore, &UserLookup), TeamActivityError> {
    let database = state
        .database
        .as_deref()
        .ok_or_else(TeamActivityError::database_not_connected)?;
    let lookup = state
        .users
        .as_deref()
        .ok_or_else(TeamActivityError::database_not_connected)?;
    Ok((database, lookup))
}

fn scope_ids(filter: &ApiKeyFilter) -> ScopeIds {
    match filter {
        ApiKeyFilter::One(key) => ScopeIds::One(key.clone()),
        ApiKeyFilter::Many(keys) => ScopeIds::Many(keys.clone()),
    }
}

// the daily read's failures: a canonical date range is the 400, everything else the analytics 500
fn pages_error(error: PagesError) -> TeamActivityError {
    let PagesError::DateRange(range) = error else {
        return TeamActivityError::Internal {
            message: format!("Failed to fetch analytics: {error}"),
        };
    };
    TeamActivityError::BadRequest {
        message: range.reason,
    }
}

mod tests;
