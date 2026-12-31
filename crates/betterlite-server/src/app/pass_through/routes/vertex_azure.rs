use axum::Router;

use super::deps::PassThroughState;

#[cfg_attr(test, mutants::skip)]
pub fn mount(router: Router, _ps: &PassThroughState) -> Router {
    // the area owner adds the Vertex AI and Azure routes
    router.merge(Router::new())
}
