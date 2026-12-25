pub mod adapters;

mod tests;

use axum::Router;

use super::deps::PassThroughState;

#[cfg_attr(test, mutants::skip)]
pub const fn mount_public(router: Router, _ps: &PassThroughState) -> Router {
    // B103 replaces this stub with the Langfuse route
    router
}
