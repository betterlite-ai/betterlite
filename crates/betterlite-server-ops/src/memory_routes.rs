mod create;
mod delete;
pub mod error;
mod list;
pub mod postgres;
mod read;
pub mod state;
pub mod table;
mod tests;
mod upsert;
mod where_sql;

use std::sync::Arc;

use axum::Router;
use axum::extract::Extension;
use axum::routing::get;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::management_effects::wrapper::default_management_auth;

use self::error::MemoryRouteError;
use self::state::MemoryRouteState;
use crate::memory_records::caller::MemoryCaller;

pub const MEMORY_PATH: &str = "/v1/memory";

// memory_endpoints.py declares {key:path}, so a key keeps its slashes
const KEY_PATH: &str = "/v1/memory/{*key}";

type Caller = Option<Extension<AuthContext>>;

// LiteLLM includes the memory router without a prefix, and every route sits behind user_api_key_auth
pub fn memory_routes(state: MemoryRouteState) -> Router {
    Router::new()
        .route(
            MEMORY_PATH,
            get(list::list_memory).post(create::create_memory),
        )
        .route(
            KEY_PATH,
            get(read::get_memory)
                .put(upsert::upsert_memory)
                .delete(delete::delete_memory),
        )
        .with_state(Arc::new(state))
}

// the key the auth layer resolved; a request that never passed that layer gets its 401
fn memory_caller(caller: Caller) -> Result<MemoryCaller, MemoryRouteError> {
    let Some(Extension(context)) = caller else {
        return Err(MemoryRouteError::Unauthenticated);
    };
    let auth = default_management_auth(context.principal.source_key.0.as_ref())
        .map_err(MemoryRouteError::Auth)?;
    MemoryCaller::try_from(&auth).map_err(MemoryRouteError::Caller)
}
