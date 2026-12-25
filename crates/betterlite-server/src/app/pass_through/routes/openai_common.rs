use axum::Router;

use super::deps::PassThroughState;

#[cfg_attr(test, mutants::skip)]
pub const fn mount(router: Router, _ps: &PassThroughState) -> Router {
    // B8606 replaces this stub with the common provider and OpenAI routes
    router
}

#[cfg_attr(test, mutants::skip)]
pub const fn mount_public(router: Router, _ps: &PassThroughState) -> Router {
    // B8606 replaces this stub with the Gemini route
    router
}
