use std::sync::Arc;

use axum::extract::{Extension, RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::list_api::links::build_page_links;
use betterlite_server_management::list_api::plan::query::decode_list_query;
use betterlite_server_management::list_api::problem::problem_response;
use betterlite_server_management::management_envelopes::{FacetListResponse, PageMeta};

use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

pub mod problem;
pub mod query;
pub mod scope;
pub mod store;
#[cfg(test)]
mod tests;

const END_USERS_PATH: &str = "/management/v1/spend_logs/end_users";
const USERS_PATH: &str = "/management/v1/spend_logs/users";

#[derive(Clone)]
pub struct SpendFacetState {
    pub store: Option<Arc<dyn store::FacetStore>>,
    pub scope: Option<Arc<dyn scope::TeamScope>>,
}

pub fn router(state: SpendFacetState) -> Router {
    Router::new()
        .route(END_USERS_PATH, get(end_users))
        .route(USERS_PATH, get(users))
        .with_state(state)
}

// the composed management router mounts this once; both paths already carry the management prefix
pub fn routes(state: &Arc<ServerState>) -> Router {
    router(dependencies(state))
}

fn dependencies(state: &Arc<ServerState>) -> SpendFacetState {
    let Some(store) = crate::app::spend::cli_writer_store(state) else {
        return SpendFacetState {
            store: None,
            scope: None,
        };
    };
    let scope = state
        .auth_key_validation
        .user_lookup(state, None)
        .map(|users| {
            let visibility = crate::spend::visibility::service::SpendLogVisibility {
                store: Arc::new(crate::spend::visibility::postgres::PostgresVisibility {
                    store: PostgresStore::clone(store.as_ref()),
                }),
                users,
            };
            Arc::new(scope::VisibilityScope { visibility }) as Arc<dyn scope::TeamScope>
        });
    SpendFacetState {
        store: Some(Arc::new(store::PostgresFacetStore { store })),
        scope,
    }
}

struct FacetRequest<'request> {
    state: &'request SpendFacetState,
    principal: &'request Principal,
    column: query::Column,
    path: &'static str,
    raw_query: Option<&'request str>,
}

async fn end_users(
    State(state): State<SpendFacetState>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    execute(FacetRequest {
        state: &state,
        principal: &context.principal,
        column: query::Column::EndUser,
        path: END_USERS_PATH,
        raw_query: raw_query.as_deref(),
    })
    .await
}

async fn users(
    State(state): State<SpendFacetState>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    execute(FacetRequest {
        state: &state,
        principal: &context.principal,
        column: query::Column::User,
        path: USERS_PATH,
        raw_query: raw_query.as_deref(),
    })
    .await
}

async fn execute(request: FacetRequest<'_>) -> Response {
    let raw = request.raw_query.unwrap_or_default();
    let decoded = decode_list_query(raw.as_bytes());
    let facet = match query::decode_spend_facet_query(&decoded) {
        Ok(facet) => facet,
        Err(error) => return error.into_response(),
    };
    let Some(store) = request.state.store.as_deref() else {
        return problem_response(&problem::database_not_connected());
    };
    let caller = match scope::team_caller(request.principal) {
        Ok(caller) => caller,
        Err(error) => {
            tracing::warn!(%error, "the spend log facet caller cannot be read");
            return problem_response(&problem::internal(request.column));
        }
    };
    let visibility = scope::visibility(request.state.scope.as_deref(), &caller).await;
    let facet_query = store::FacetQuery {
        column: request.column,
        window: facet.window,
        pattern: facet.pattern,
        visibility,
        page: facet.page,
        page_size: facet.page_size,
    };
    if store::native_offset(facet_query.page, facet_query.page_size).is_none() {
        // LiteLLM binds this offset as a bigint, so its query raises and its catch-all answers
        // 500; the inner scan is capped at 10000 rows, so betterlite answers the empty page
        return page_response(&facet_query, &decoded.pairs, request.path, Vec::new());
    }
    match store.facet_values(&facet_query).await {
        Ok(values) => page_response(&facet_query, &decoded.pairs, request.path, values),
        Err(error) => {
            tracing::warn!(%error, "the spend log facet query failed");
            problem_response(&problem::internal(request.column))
        }
    }
}

fn page_response(
    query: &store::FacetQuery,
    pairs: &[(String, String)],
    path: &str,
    values: Vec<String>,
) -> Response {
    let size = usize::try_from(query.page_size).unwrap_or(usize::MAX);
    let has_more = values.len() > size;
    let data: Vec<String> = values.into_iter().take(size).collect();
    Json(FacetListResponse {
        data,
        meta: PageMeta {
            page: query.page,
            page_size: query.page_size,
            has_more,
        },
        links: build_page_links(path, pairs, query.page, has_more),
    })
    .into_response()
}
