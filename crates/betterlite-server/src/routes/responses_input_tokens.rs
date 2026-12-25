use std::sync::Arc;

use axum::Router;
use betterlite_core::api::api_boundaries::ApiLimits;

use self::unbuilt::UnbuiltCompact;
use crate::api::responses_input_tokens::ports::{
    Authentication, ResponsesInputTokensState, ServerTokenCounter,
};
use crate::api::responses_input_tokens::routes as adapter_routes;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::route_pre_call::MessagesStep;
use crate::state::ServerState;

mod tests;
mod unbuilt;

// B014 swaps its processor for the production port here
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let config = &state.config;
    let adapter = ResponsesInputTokensState {
        limits: ApiLimits::default(),
        request_body: config.sections.request_body,
        authentication: if config.general_settings.master_key.is_some() {
            Authentication::Required
        } else {
            Authentication::Optional
        },
        version: env!("CARGO_PKG_VERSION").to_owned(),
        cache: Some(Arc::clone(&state.shared.tool_calls)),
        pre_call: Arc::new(MessagesStep(pre_call_step(state))),
        compact: Arc::new(UnbuiltCompact),
        counter: Arc::new(ServerTokenCounter {
            server: Arc::clone(state),
        }),
    };
    adapter_routes(Arc::new(adapter))
}
