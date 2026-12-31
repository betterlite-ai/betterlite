use axum::Router;

use super::deps::PassThroughState;

#[cfg_attr(test, mutants::skip)]
pub fn mount(router: Router, _ps: &PassThroughState) -> Router {
    // the area owner adds the OpenAI and common provider routes
    router.merge(Router::new())
}

#[cfg_attr(test, mutants::skip)]
pub fn mount_public(router: Router, _ps: &PassThroughState) -> Router {
    // the area owner adds the public OpenAI pass-through routes
    router.merge(Router::new())
}
