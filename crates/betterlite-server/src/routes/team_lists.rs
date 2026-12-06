use std::sync::Arc;

use axum::extract::{Extension, MatchedPath, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::team_list_query::TeamListRejectionDetail;
use betterlite_server_management::team_lists::legacy::list_team;
use betterlite_server_management::team_lists::params::{LegacyParams, UiParams, V2Params};
use betterlite_server_management::team_lists::ui::ui_view_teams;
use betterlite_server_management::team_lists::v2::list_team_v2;
use betterlite_server_management::team_lists::{
    DB_NOT_CONNECTED, TeamListError, UI_NO_DB, UiError, V2_NO_DB,
};
use serde::Serialize;

use self::query::{decode_legacy_query, decode_ui_query, decode_v2_query};
use self::wrapper::managed_route;
use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::{ManagementCall, default_management_auth};
use crate::mcp_toolsets_and_sessions::RequestParentSpan;
use crate::state::ServerState;

struct TeamListState {
    store: Option<Arc<PostgresStore>>,
    lookup: Option<Arc<UserLookup>>,
    availability: Availability,
}

struct NoStore;

impl TeamListState {
    fn client(&self) -> Result<PrismaClient<'_>, NoStore> {
        let Some(store) = self.store.as_deref() else {
            return Err(NoStore);
        };
        Ok(PrismaClient {
            writer: store,
            reader: store,
            availability: &self.availability,
        })
    }
}

// the decoded query of a route that takes the management auth; both reach the same access check
enum ManagedParams {
    V2(V2Params),
    Legacy(LegacyParams),
}

impl ManagedParams {
    fn no_db(&self) -> Response {
        match self {
            Self::V2(_) => no_db(StatusCode::INTERNAL_SERVER_ERROR, V2_NO_DB),
            Self::Legacy(_) => no_db(StatusCode::BAD_REQUEST, DB_NOT_CONNECTED),
        }
    }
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

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store = cli_writer_store(state);
    let lookup = state.auth_key_validation.user_lookup(state, None);
    router(TeamListState {
        store,
        lookup,
        availability: Availability::default(),
    })
}

fn router(team_list: TeamListState) -> Router {
    Router::new()
        .route("/v2/team/list", get(team_list_route))
        .route("/team/list", get(team_list_route))
        .route("/team/filter/ui", get(team_list_route))
        .with_state(Arc::new(team_list))
}

// FastAPI resolves the auth dependency (401), then binds the query (422), then runs the body
async fn team_list_route(
    State(state): State<Arc<TeamListState>>,
    caller: Option<Extension<AuthContext>>,
    parent: Option<Extension<RequestParentSpan>>,
    matched: MatchedPath,
    RawQuery(raw): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let parent_span = parent.as_ref().map(|extension| &extension.0.0);
    match matched.as_str() {
        "/v2/team/list" => {
            let source = context.principal.source_key.0.as_ref();
            match decode_v2_query(raw.as_deref()) {
                Ok(params) => {
                    managed_list(&state, source, parent_span, ManagedParams::V2(params)).await
                }
                Err(body) => (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response(),
            }
        }
        "/team/list" => {
            let source = context.principal.source_key.0.as_ref();
            let params = ManagedParams::Legacy(decode_legacy_query(raw.as_deref()));
            managed_list(&state, source, parent_span, params).await
        }
        "/team/filter/ui" => match decode_ui_query(raw.as_deref()) {
            Ok(params) => ui_list(&state, &params).await,
            Err(body) => (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response(),
        },
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn managed_list(
    state: &TeamListState,
    source: Option<&UserAPIKeyAuth>,
    parent: Option<&LiveSpan>,
    params: ManagedParams,
) -> Response {
    let Ok(client) = state.client() else {
        return params.no_db();
    };
    let Some(lookup) = state.lookup.as_deref() else {
        return internal_error();
    };
    let Ok(auth) = default_management_auth(source) else {
        return internal_error();
    };
    let function_name = match &params {
        ManagedParams::V2(_) => "list_team_v2",
        ManagedParams::Legacy(_) => "list_team",
    };
    let call = ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source,
        parent_otel_span: parent,
        http_request: None,
    };
    match params {
        ManagedParams::V2(list_params) => {
            let page = list_team_v2(lookup, &auth, client, &list_params);
            teams_response(managed_route(call, &auth, page).await)
        }
        ManagedParams::Legacy(list_params) => {
            let page = list_team(lookup, &auth, client, &list_params);
            teams_response(managed_route(call, &auth, page).await)
        }
    }
}

async fn ui_list(state: &TeamListState, params: &UiParams) -> Response {
    let Ok(client) = state.client() else {
        return no_db(StatusCode::INTERNAL_SERVER_ERROR, UI_NO_DB);
    };
    match ui_view_teams(client, params).await {
        Ok(teams) => {
            let fields: Vec<_> = teams.iter().map(|team| &team.fields).collect();
            Json(fields).into_response()
        }
        Err(error) => ui_failure(&error),
    }
}

fn teams_response<T>(result: Result<T, TeamListError>) -> Response
where
    T: Serialize,
{
    match result {
        Ok(response) => Json(response).into_response(),
        Err(error) => route_failure(&error),
    }
}

fn route_failure(error: &TeamListError) -> Response {
    if let Some(rejection) = error.rejection() {
        return (
            status_of(rejection.status()),
            Json(DetailBody {
                detail: rejection.detail(),
            }),
        )
            .into_response();
    }
    tracing::error!(%error, "the team list request failed");
    match error {
        TeamListError::InvalidStatus => (
            StatusCode::BAD_REQUEST,
            Json(DetailBody {
                detail: TeamListRejectionDetail {
                    error: error.to_string(),
                },
            }),
        )
            .into_response(),
        TeamListError::Query(_)
        | TeamListError::Memberships(_)
        | TeamListError::Database(_)
        | TeamListError::StoredRow(_) => internal_error(),
    }
}

fn ui_failure(error: &UiError) -> Response {
    tracing::error!(%error, "Error searching teams");
    // the query's own try answers with the detail string; a row the model rejects fails after the handler returns
    let UiError::Database(database) = error else {
        return internal_error();
    };
    let body = DetailBody {
        detail: format!("Error searching teams: {database}"),
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

fn no_db(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(DetailBody {
            detail: TeamListRejectionDetail {
                error: message.to_owned(),
            },
        }),
    )
        .into_response()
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

const fn status_of(code: u16) -> StatusCode {
    match code {
        400 => StatusCode::BAD_REQUEST,
        401 => StatusCode::UNAUTHORIZED,
        403 => StatusCode::FORBIDDEN,
        404 => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

mod query;

mod tests;

mod wrapper;
