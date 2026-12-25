use axum::Router;

use super::deps::PassThroughState;

#[cfg_attr(test, mutants::skip)]
pub const fn mount(router: Router, _ps: &PassThroughState) -> Router {
    // B8609 and B10026 replace this stub with the Fal, AssemblyAI, TinyFish, VLLM, GigaChat and Watsonx routes
    router
}
