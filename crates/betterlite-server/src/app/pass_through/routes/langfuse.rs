pub mod adapters;

mod tests;

use axum::Router;

use super::deps::PassThroughState;

#[cfg_attr(test, mutants::skip)]
pub fn mount_public(router: Router, _ps: &PassThroughState) -> Router {
    // the area owner adds the public Langfuse routes
    router.merge(Router::new())
}
