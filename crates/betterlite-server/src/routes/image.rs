use std::sync::Arc;

use axum::Router;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_http::proxy::ProxiedClient;
use betterlite_provider::vertex_media_dispatch::image_media::{VertexImages, identity_settings};
use betterlite_vertex::credential_sources::sdk::SystemClock;
use secrecy::ExposeSecret as _;

use crate::api::image_routes;
use crate::api::image_routes::operations::GenerationSetup;
use crate::api::image_routes::{ImageCalls, ImageState};
use crate::api::rerank_routes::direct::environment;
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::app::inference::pre_call::{pre_call_step, step_over, step_settings};
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;
use crate::state::shared::SharedCli;

struct ImageEnvironment<'state> {
    state: &'state ServerState,
}

impl EnvironmentLookup for ImageEnvironment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        match self.state.config.environment_variables.get(name) {
            Some(Some(secret)) => Some(secret.expose_secret().to_owned()),
            Some(None) => None,
            None => self.state.shared.environment.get(name).cloned(),
        }
    }
}

// the six image paths are registered once, by the api module that owns their handlers
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let config = &state.config;
    let images = vertex_images(state);
    let image_state = ImageState {
        calls: Arc::new(ImageCalls {
            executor: Arc::clone(&state.executor),
            generation: GenerationSetup::new(
                config,
                environment(state),
                state.shared.live_secrets.clone(),
                state.shared.aws_credentials.clone(),
            ),
        }),
        dispatch: Arc::new(
            Dispatch::new(
                state.executor.deployments.clone(),
                Arc::new(NoRules),
                Arc::new(TracingCallLog),
            )
            .with_image_media(Arc::new(images)),
        ),
        // generation resolves with B1102's image_generation kind before the step, so the step must not rewrite it again
        pre_call_generation: step_over(
            state,
            step_settings(config, ModelDefaults::default(), SharedCli::default()),
        ),
        // image edits run base_process_llm_request, which reads the CLI model and the user_* overrides
        pre_call_edit: pre_call_step(state),
        model_defaults: ModelDefaults::from(&config.sections.moderation_model),
        hooks: HandlerHooks::from_server(state),
        include_call_id: config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
        detailed_timing: config.sections.detailed_timing,
        limits: ApiLimits::default(),
    };
    image_routes::mount(Arc::new(image_state))
}

fn vertex_images(state: &ServerState) -> VertexImages<ProxiedClient> {
    let config = &state.config;
    let identity = config
        .sections
        .vertex_image_identity_settings(&ImageEnvironment { state })
        .map(|settings| identity_settings(&settings));
    VertexImages {
        identity,
        shaping: config.sections.vertex_schema_shaping.clone(),
        cache: vertex_credential_cache(state),
        transport: state.executor.client.clone(),
        clock: Arc::new(SystemClock),
    }
}
