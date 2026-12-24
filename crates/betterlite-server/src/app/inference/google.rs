mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::api::genai_routes;
use crate::api::genai_routes::ports::GenaiRoutesState;
use crate::app::inference::google_count_tokens::{ContentTranslator, ProxyTokenCounter};
use crate::app::inference::google_generation::GoogleGeneration;
use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::state::ServerState;

// The Google API routes, merged where the key check covers them; B098 hands this pre-call step to the interaction routes too
pub fn mount(
    router: Router,
    state: &Arc<ServerState>,
    calls: &RouterCalls,
) -> Result<Router, RouterCallsError> {
    let pre_call = pre_call_step(state);
    let sdk_call = Arc::new(
        GoogleSdkCall::new(state, &state.shared.environment).map_err(RouterCallsError::Genai)?,
    );
    let generation = GoogleGeneration {
        state: Arc::clone(state),
        pre_call,
        sdk_call: Arc::clone(&sdk_call),
        generic: Arc::clone(&calls.generic),
    };
    let error_body = &state.config.sections.error_body_call_id;
    let genai = genai_routes::routes::<UserAPIKeyAuth>(GenaiRoutesState {
        generation: Arc::new(generation),
        translator: ContentTranslator::new(sdk_call),
        token_counter: ProxyTokenCounter::new(state),
        include_call_id_in_error_body: error_body.include_call_id_in_error_body,
    });
    Ok(router.merge(genai))
}
