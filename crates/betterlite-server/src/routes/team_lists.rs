use std::sync::Arc;

use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::team_list_query::TeamListRejectionDetail;
use betterlite_server_management::team_lists::legacy::list_team;
use betterlite_server_management::team_lists::ui::ui_view_teams;
use betterlite_server_management::team_lists::v2::list_team_v2;
use betterlite_server_management::team_lists::{
    DB_NOT_CONNECTED, TeamListError, UI_NO_DB, UiError, V2_NO_DB,
};
use serde::Serialize;

use self::query::{decode_legacy_query, decode_ui_query, decode_v2_query};
use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::default_management_auth;
use crate::state::ServerState;
use crate::tracing_routes::router::ValidationBody;

struct TeamListState {
    store: Option<Arc<PostgresStore>>,
    lookup: Option<Arc<UserLookup>>,
}

#[derive(Serialize)]
struct DetailBody<Detail> {
    detail: Detail,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

#[must_use]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store = cli_writer_store(state);
    let lookup = state.auth_key_validation.user_lookup(state, None);
    Router::new()
        .route("/v2/team/list", get(list_v2))
        .route("/team/list", get(list_legacy))
        .route("/team/filter/ui", get(list_ui))
        .with_state(Arc::new(TeamListState { store, lookup }))
}

// FastAPI resolves the auth dependency (401), then binds the query (422), then runs the body
async fn list_v2(
    State(state): State<Arc<TeamListState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let params = match decode_v2_query(raw.as_deref()) {
        Ok(params) => params,
        Err(body) => return validation_failure(body),
    };
    let Some(store) = state.store.as_deref() else {
        return v2_no_db();
    };
    let Some(lookup) = state.lookup.as_deref() else {
        return internal_error();
    };
    let Ok(auth) = default_management_auth(context.principal.source_key.0.as_ref()) else {
        return internal_error();
    };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    match list_team_v2(lookup, &auth, client, &params).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => route_failure(&error),
    }
}

async fn list_legacy(
    State(state): State<Arc<TeamListState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let params = decode_legacy_query(raw.as_deref());
    let Some(store) = state.store.as_deref() else {
        return no_db(StatusCode::BAD_REQUEST, DB_NOT_CONNECTED);
    };
    let Some(lookup) = state.lookup.as_deref() else {
        return internal_error();
    };
    let Ok(auth) = default_management_auth(context.principal.source_key.0.as_ref()) else {
        return internal_error();
    };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    match list_team(lookup, &auth, client, &params).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => route_failure(&error),
    }
}

async fn list_ui(
    State(state): State<Arc<TeamListState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let params = match decode_ui_query(raw.as_deref()) {
        Ok(params) => params,
        Err(body) => return validation_failure(body),
    };
    let Some(store) = state.store.as_deref() else {
        return no_db(StatusCode::INTERNAL_SERVER_ERROR, UI_NO_DB);
    };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    match ui_view_teams(client, &params).await {
        Ok(teams) => Json(teams).into_response(),
        Err(error) => ui_failure(&error),
    }
}

fn route_failure(error: &TeamListError) -> Response {
    if let Some(rejection) = error.rejection() {
        return detail_response(status_of(rejection.status()), rejection.detail());
    }
    tracing::error!(%error, "the team list request failed");
    match error {
        TeamListError::InvalidStatus => detail_response(
            StatusCode::BAD_REQUEST,
            TeamListRejectionDetail {
                error: error.to_string(),
            },
        ),
        TeamListError::Query(_)
        | TeamListError::Memberships(_)
        | TeamListError::Database(_)
        | TeamListError::KeyRow(_) => internal_error(),
    }
}

fn ui_failure(error: &UiError) -> Response {
    tracing::error!(%error, "Error searching teams");
    match error {
        // the query's own try answers with the detail string; a row the response model rejects
        // fails after the handler returns, in FastAPI's generic envelope
        UiError::Record(_) => internal_error(),
        UiError::Database(_) => {
            let body = DetailBody {
                detail: format!("Error searching teams: {error}"),
            };
            (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
        }
    }
}

fn validation_failure(body: ValidationBody) -> Response {
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

fn v2_no_db() -> Response {
    no_db(StatusCode::INTERNAL_SERVER_ERROR, V2_NO_DB)
}

fn no_db(status: StatusCode, message: &str) -> Response {
    detail_response(
        status,
        TeamListRejectionDetail {
            error: message.to_owned(),
        },
    )
}

fn detail_response(status: StatusCode, detail: TeamListRejectionDetail) -> Response {
    (status, Json(DetailBody { detail })).into_response()
}

fn internal_error() -> Response {
    let body = InternalBody {
        error: InternalMessage {
            message: "Internal server error",
            error_type: "internal_server_error",
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

fn status_of(code: u16) -> StatusCode {
    match code {
        400 => StatusCode::BAD_REQUEST,
        401 => StatusCode::UNAUTHORIZED,
        403 => StatusCode::FORBIDDEN,
        404 => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

mod query;

#[cfg(test)]
mod tests;
