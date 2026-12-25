use axum::Router;

use super::deps::PassThroughState;

#[cfg_attr(test, mutants::skip)]
pub const fn mount(router: Router, _ps: &PassThroughState) -> Router {
    // B8607 replaces this stub with the Bedrock, Comprehend Medical, Azure Speech and Transcribe routes
    router
}
