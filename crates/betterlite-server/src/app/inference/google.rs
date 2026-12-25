mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;

use crate::api::agents::collection_routes;
use crate::api::agents::collection_routes::AgentCollectionState;
use crate::api::genai_routes;
use crate::api::genai_routes::ports::GenaiRoutesState;
use crate::app::inference::google_agents::GoogleAgents;
use crate::app::inference::google_count_tokens::{ContentTranslator, ProxyTokenCounter};
use crate::app::inference::google_generation::GoogleGeneration;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::RouterCalls;
use crate::state::ServerState;

// The Google API routes, merged where the key check covers them; B098 hands this pre-call step to the interaction routes too
pub fn mount(router: Router, state: &Arc<ServerState>, calls: &RouterCalls) -> Router {
    let pre_call = pre_call_step(state);
    let generation = GoogleGeneration {
        state: Arc::clone(state),
        pre_call: Arc::clone(&pre_call),
        sdk_call: Arc::clone(&calls.genai),
        generic: Arc::clone(&calls.generic),
    };
    let error_body = &state.config.sections.error_body_call_id;
    let genai = genai_routes::routes::<UserAPIKeyAuth>(GenaiRoutesState {
        generation: Arc::new(generation),
        translator: ContentTranslator::new(Arc::clone(&calls.genai)),
        token_counter: ProxyTokenCounter::new(state),
        include_call_id_in_error_body: error_body.include_call_id_in_error_body,
    });
    let agents = collection_routes::routes::<UserAPIKeyAuth>(AgentCollectionState {
        pre_call,
        processing: Arc::<GoogleAgents>::clone(&calls.agents),
        request_body: state.config.sections.request_body,
        limits: ApiLimits::default(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    });
    router.merge(genai).merge(agents)
}
