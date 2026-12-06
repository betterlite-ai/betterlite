use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::extract::RawQuery;
use axum::extract::State;
use axum::response::IntoResponse as _;
use axum::response::Response;
use axum::routing::get;

use crate::auth::auth_identity::AuthContext;
use crate::caller_identity::caller_identity;
use crate::error_body;
use crate::list_api::execute::ListCall;
use crate::list_api::execute::handle_list;
use crate::list_api::plan::query::decode_list_query;
use crate::list_api::plan::types::Scope;
use crate::list_api::problem::problem_response;
use crate::management_guards::caller::caller_has_admin_view;
use crate::state::ServerState;

use self::execute::StoreExecutor;
use self::item::BudgetListItem;
use self::spec::budgets_list_spec;
use self::spec::database_not_connected;
use self::spec::internal_server_error;
use self::store::BudgetListStore;
use self::store::PostgresBudgetListStore;

pub mod item;
pub mod store;

mod execute;
mod spec;

mod tests;

const BUDGETS_PATH: &str = "/management/v1/budgets";

#[derive(Clone)]
pub struct BudgetListState {
    pub store: Option<Arc<dyn BudgetListStore>>,
}

impl BudgetListState {
    #[must_use]
    pub fn for_server(server: &Arc<ServerState>) -> Self {
        let store: Option<Arc<dyn BudgetListStore>> = crate::app::spend::cli_writer_store(server)
            .map(|store| -> Arc<dyn BudgetListStore> {
                Arc::new(PostgresBudgetListStore { store })
            });
        Self { store }
    }
}

pub fn router(state: BudgetListState) -> Router {
    Router::new()
        .route(BUDGETS_PATH, get(list_budgets))
        .with_state(state)
}

async fn list_budgets(
    State(state): State<BudgetListState>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    // LiteLLM checks the database before it builds the scoped plan, so an unbooted proxy answers 503 even to a forbidden caller
    let Some(store) = state.store.as_deref() else {
        return problem_response(&database_not_connected());
    };
    let Some(Extension(context)) = caller else {
        return error_body::unauthenticated();
    };
    let scope = if caller_has_admin_view(&context.principal) {
        Scope::All
    } else {
        let Ok(identity) = caller_identity(&context.principal) else {
            return problem_response(&internal_server_error());
        };
        Scope::Denied(format!(
            "Only proxy admins can list budgets, your role={}",
            identity.user_role.as_deref().unwrap_or("None")
        ))
    };
    let query = raw_query.as_deref().unwrap_or_default();
    execute_list(store, &scope, query.as_bytes()).await
}

async fn execute_list(store: &dyn BudgetListStore, scope: &Scope, raw_query: &[u8]) -> Response {
    let requested = decode_list_query(raw_query);
    let executor = StoreExecutor {
        store,
        failed: AtomicBool::new(false),
    };
    let listed = handle_list(
        &budgets_list_spec(),
        &executor,
        ListCall {
            params: &requested.last_value,
            pairs: &requested.pairs,
            scope,
            path: BUDGETS_PATH,
        },
        |item| item,
    )
    .await;
    let response = match listed {
        Ok(response) => response,
        Err(problem) => return problem.into_response(),
    };
    if executor.failed.load(Ordering::SeqCst) {
        return problem_response(&internal_server_error());
    }
    Json(response).into_response()
}
