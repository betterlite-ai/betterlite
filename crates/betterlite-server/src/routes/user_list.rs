use std::sync::Arc;

use axum::extract::{Extension, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json as DetailJson;
use betterlite_server_management::user_list::error::UserListError;
use betterlite_server_management::user_list::postgres::PostgresUserList;
use betterlite_server_management::user_list::query::decode_user_list_query;
use betterlite_server_management::user_list::scope::UserSource;
use betterlite_server_management::user_list::{UserListStore, list_users};
use indexmap::IndexMap;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::error_handlers::handlers::http_exception_response;
use crate::error_handlers::request::{ErrorRequest, HttpException};
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};
use crate::state::ServerState;

struct UserListState {
    server: Arc<ServerState>,
    store: Option<Arc<PostgresStore>>,
    users: Option<Arc<UserLookup>>,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/user/list", get(list))
        .with_state(Arc::new(UserListState {
            server: Arc::clone(state),
            store: cli_writer_store(state),
            users: state.auth_key_validation.user_lookup(state, None),
        }))
}

#[cfg_attr(test, mutants::skip)]
async fn list(
    State(state): State<Arc<UserListState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let query = match decode_user_list_query(raw.as_deref().unwrap_or_default().as_bytes()) {
        Ok(query) => query,
        Err(body) => return (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response(),
    };
    let repository = state
        .store
        .as_deref()
        .map(|store| PostgresUserList { store });
    let store = repository
        .as_ref()
        .map(|postgres| -> &dyn UserListStore { postgres });
    let users = state
        .users
        .as_deref()
        .map(|lookup| -> &dyn UserSource { lookup });
    match list_users(store, users, &context.principal, query).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => failure(&state.server, &headers, &error),
    }
}

#[cfg_attr(test, mutants::skip)]
fn failure(state: &ServerState, headers: &HeaderMap, error: &UserListError) -> Response {
    let request = ErrorRequest {
        method: &Method::GET,
        path: "/user/list",
        headers,
        span: None,
        span_logger: None,
        otel_v2: false,
        notices: state.proxy_diagnostics.notices.as_ref(),
        include_call_id_in_error_body: state
            .config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
    };
    if let Some(status) = error.http_status() {
        let exception = HttpException {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            detail: DetailJson::Object(IndexMap::from([(
                String::from("error"),
                DetailJson::Text(error.to_string()),
            )])),
            headers: HeaderMap::new(),
        };
        return http_exception_response(request, &exception);
    }
    unhandled_error_response(
        request,
        &UnhandledFailure {
            exception_type: "Exception",
            message: &error.to_string(),
            cause: Some(error),
        },
    )
}

mod tests;
