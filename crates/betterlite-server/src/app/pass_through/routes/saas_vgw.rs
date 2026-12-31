pub mod vgw;

use axum::Router;

use super::deps::PassThroughState;

#[cfg_attr(test, mutants::skip)]
pub fn mount(router: Router, _ps: &PassThroughState) -> Router {
    // the area owner adds the SaaS provider and VGW routes
    router.merge(Router::new())
}
