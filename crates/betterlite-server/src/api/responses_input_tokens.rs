mod body;
mod compact;
pub mod ports;
mod tokens;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;

use self::ports::ResponsesInputTokensState;

// responses/compact's three aliases, POST only
pub const COMPACT_PATHS: [&str; 3] = [
    "/v1/responses/compact",
    "/responses/compact",
    "/openai/v1/responses/compact",
];
// responses/input_tokens' three aliases, POST only
pub const INPUT_TOKENS_PATHS: [&str; 3] = [
    "/v1/responses/input_tokens",
    "/responses/input_tokens",
    "/openai/v1/responses/input_tokens",
];
// the OpenAPI tag both LiteLLM route blocks carry on every alias
pub const OPENAPI_TAG: &str = "responses";

pub fn routes(state: Arc<ResponsesInputTokensState>) -> Router {
    let mut router = Router::new();
    for path in COMPACT_PATHS {
        router = router.route(path, post(compact::responses_compact));
    }
    for path in INPUT_TOKENS_PATHS {
        router = router.route(path, post(tokens::responses_input_tokens));
    }
    // B1087's ApiLimits owns the JSON limit; axum's 2 MB extractor default would answer first
    router.layer(DefaultBodyLimit::disable()).with_state(state)
}

// the cache and the key view are built once when the router is mounted, so a failure to build them is a construction bug
pub(super) fn internal_failure() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
}
