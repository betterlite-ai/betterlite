use axum::extract::Extension;
use axum::response::Response;

use crate::debug_routes::unsupported::unsupported_runtime;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;

mod tests;

pub(super) async fn handler(caller: Option<Extension<AuthContext>>) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    unsupported_runtime("the native runtime has no Python asyncio event loop to inspect")
}
