use std::sync::Arc;

use axum::extract::{Extension, MatchedPath, RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::list_api::links::build_page_links;
use betterlite_server_management::list_api::problem::problem_response;
use betterlite_server_management::management_envelopes::{FacetListResponse, PageMeta};

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::spend::visibility::postgres::PostgresVisibility;
use crate::spend::visibility::service::SpendLogVisibility;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

pub mod problem;
pub mod query;
pub mod scope;
pub mod store;
mod tests;

pub const END_USERS_PATH: &str = "/management/v1/spend_logs/end_users";
pub const USERS_PATH: &str = "/management/v1/spend_logs/users";
// the route-match gate admits both paths; its management_routes() table leaves SPEND_TRACKING_ROUTES out
pub const PATHS: [&str; 2] = [END_USERS_PATH, USERS_PATH];

#[derive(Clone)]
pub struct SpendFacetState {
    pub store: Option<Arc<dyn store::FacetStore>>,
    pub scope: Option<Arc<dyn scope::TeamScope>>,
}

pub fn router(state: SpendFacetState) -> Router {
    Router::new()
        .route(END_USERS_PATH, get(facet))
        .route(USERS_PATH, get(facet))
        .with_state(state)
}

// the composed management router mounts this once; both paths already carry the management prefix
pub fn routes(state: &Arc<ServerState>) -> Router {
    let Some(store) = cli_writer_store(state) else {
        return router(SpendFacetState {
            store: None,
            scope: None,
        });
    };
    let scope = state.auth_key_validation.user_lookup(state, None).map(
        |users| -> Arc<dyn scope::TeamScope> {
            let visibility = SpendLogVisibility {
                store: Arc::new(PostgresVisibility {
                    store: PostgresStore::clone(store.as_ref()),
                }),
                users,
            };
            Arc::new(visibility)
        },
    );
    router(SpendFacetState {
        store: Some(Arc::new(store::PostgresFacetStore { store })),
        scope,
    })
}

struct FacetRequest<'request> {
    state: &'request SpendFacetState,
    principal: &'request Principal,
    column: query::Column,
    path: &'static str,
    raw_query: Option<&'request str>,
}

async fn facet(
    State(state): State<SpendFacetState>,
    caller: Option<Extension<AuthContext>>,
    matched: MatchedPath,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let end_user = matched.as_str() == END_USERS_PATH;
    let column = if end_user {
        query::Column::EndUser
    } else {
        query::Column::User
    };
    execute(FacetRequest {
        state: &state,
        principal: &context.principal,
        column,
        path: if end_user { END_USERS_PATH } else { USERS_PATH },
        raw_query: raw_query.as_deref(),
    })
    .await
}

async fn execute(request: FacetRequest<'_>) -> Response {
    let raw = request.raw_query.unwrap_or_default();
    let decoded = match query::decode_spend_facet_query_bytes(raw.as_bytes()) {
        Ok(decoded) => decoded,
        Err(error) => return error.into_response(),
    };
    let facet = decoded.query;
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
    if !native_offset_fits(&facet_query) {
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

// LiteLLM's driver cannot bind an offset past a bigint; the 10000-row scan makes such a page empty
fn native_offset_fits(query: &store::FacetQuery) -> bool {
    let offset = query.page.saturating_sub(1).saturating_mul(query.page_size);
    i64::try_from(offset).is_ok()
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
