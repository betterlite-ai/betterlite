use std::sync::Arc;

use axum::Router;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};

use crate::api::image_routes;
use crate::api::image_routes::success::PassthroughHooks;
use crate::api::image_routes::{ImageCalls, ImageState};
use crate::state::ServerState;

// the six image paths are registered once, by the api module that owns their handlers
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let config = &state.config;
    let moderation = &config.sections.moderation_model;
    let model_defaults = ModelDefaults {
        completion_model: moderation.completion_model.clone(),
        image_generation_model: moderation.image_generation_model.clone(),
        moderation_model: moderation.moderation_model.clone(),
    };
    let image_state = ImageState {
        calls: Arc::new(ImageCalls {
            executor: Arc::clone(&state.executor),
        }),
        dispatch: Arc::new(Dispatch::new(
            state.executor.deployments.clone(),
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        )),
        // generation resolves with B1102's image_generation kind before the step, so the step must not rewrite it again
        pre_call_generation: image_routes::standalone_step(config, ModelDefaults::default()),
        pre_call_edit: image_routes::standalone_step(config, model_defaults.clone()),
        model_defaults,
        hooks: Arc::new(PassthroughHooks),
        include_call_id: config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
        detailed_timing: config.sections.detailed_timing,
        limits: ApiLimits::default(),
    };
    image_routes::mount(Arc::new(image_state))
}
