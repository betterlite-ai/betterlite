use std::sync::Arc;

use axum::Router;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::ModelDefaults;

use self::unbuilt::UnbuiltCompact;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_input_tokens::ports::{
    Authentication, ResponsesInputTokensState, ServerTokenCounter,
};
use crate::api::responses_input_tokens::routes as adapter_routes;
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::state::ServerState;

mod tests;
mod unbuilt;

// B8804 swaps the standalone pre-call step and B014's processor for the production ports here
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
        pre_call: Arc::new(PreCallStep::<MessagesKey>::standalone(PreCallSettings {
            fallback_errors: config.sections.fallback_errors.clone(),
            pre_call: config.sections.pre_call.clone(),
            overrides: state.shared.cli.cli_overrides.clone(),
            user_model: state.shared.cli.user_model.clone(),
            model_defaults: ModelDefaults::default(),
        })),
        compact: Arc::new(UnbuiltCompact),
        counter: Arc::new(ServerTokenCounter {
            server: Arc::clone(state),
        }),
    };
    adapter_routes(Arc::new(adapter))
}
