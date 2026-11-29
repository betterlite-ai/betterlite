mod arm;
pub mod chirp;
pub mod error;
pub mod gemini;
mod gemini_config;
pub mod json;
pub mod meta;
mod tests;

use std::sync::Arc;

use betterlite_config::sections::studio_identity::Settings as StudioSettings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_schema_shaping::Settings as SchemaSettings;
use betterlite_context::resource_config_selection::realtime::RealtimeConfigTag;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::vertex_chirp::ids::UuidChirpIds;
use betterlite_core::api::vertex_realtime_factory::{
    VertexRealtimeConfig, VertexRealtimeError, VertexRealtimeInput, VertexRegionPolicy,
    vertex_realtime_config,
};
use betterlite_models::catalog::ModelCatalog;
use betterlite_vertex::endpoint_target::region::select_region;

use crate::api::realtime_websocket_session::{RealtimeConfigs, VertexConfigRequest};

pub use self::arm::RealtimeProviderConfig;

use self::chirp::ChirpBackends;
use self::gemini::GeminiLive;
use self::meta::MetaArm;

// what the arms read, built once by the caller: the catalog, the limits, the Studio and Vertex sections and the deferred-setup switch
pub struct ProviderRealtimeSettings {
    pub catalog: Arc<ModelCatalog>,
    pub limits: ApiLimits,
    pub studio: StudioSettings,
    pub vertex: VertexSettings,
    pub schema: SchemaSettings,
    pub defer_setup: bool,
}

// LiteLLM's get_provider_realtime_config: a new Gemini or Meta config for every call, while Vertex goes through vertex_realtime_config
pub struct ProviderRealtimeConfigs {
    settings: ProviderRealtimeSettings,
    chirps: ChirpBackends,
}

impl ProviderRealtimeConfigs {
    #[must_use]
    pub fn new(settings: ProviderRealtimeSettings) -> Self {
        Self {
            settings,
            chirps: ChirpBackends::production(),
        }
    }

    #[must_use]
    pub fn with_chirp_backends(settings: ProviderRealtimeSettings, chirps: ChirpBackends) -> Self {
        Self { settings, chirps }
    }
}

impl RealtimeConfigs for ProviderRealtimeConfigs {
    type Config = RealtimeProviderConfig;

    fn provider_config(&self, tag: RealtimeConfigTag) -> Arc<Self::Config> {
        let settings = &self.settings;
        match tag {
            RealtimeConfigTag::Gemini => {
                let config = GeminiLive::studio(
                    Arc::clone(&settings.catalog),
                    settings.schema.clone(),
                    settings.defer_setup,
                    settings.limits,
                    settings.studio.environment_key.clone(),
                );
                Arc::new(RealtimeProviderConfig::Gemini(Box::new(config)))
            }
            RealtimeConfigTag::Meta => Arc::new(RealtimeProviderConfig::Meta(Box::new(
                MetaArm::production(settings.limits),
            ))),
        }
    }

    fn vertex_config(
        &self,
        request: VertexConfigRequest<'_>,
    ) -> Result<Arc<Self::Config>, VertexRealtimeError> {
        let settings = &self.settings;
        // LiteLLM's realtime_api/main.py falls back to litellm.vertex_project and vertex_location before the config is built
        let project = if request.project.is_empty() {
            settings
                .vertex
                .project
                .as_deref()
                .unwrap_or(request.project)
        } else {
            request.project
        };
        let location = request.location.or(settings.vertex.location.as_deref());
        let config = vertex_realtime_config(
            VertexRealtimeInput {
                model: request.model,
                project,
                location,
                access_token: request.access_token.clone(),
                resolve_access_token: Arc::clone(request.resolve_access_token),
                catalog: Arc::clone(&settings.catalog),
                limits: settings.limits,
                ids: Box::new(UuidChirpIds::default()),
            },
            self,
            self.chirps.clone(),
        )?;
        Ok(Arc::new(match config {
            VertexRealtimeConfig::Chirp(chirp) => RealtimeProviderConfig::Chirp(chirp),
            VertexRealtimeConfig::Live(live) => {
                let config = GeminiLive::vertex(
                    *live,
                    Arc::clone(&settings.catalog),
                    settings.schema.clone(),
                    settings.defer_setup,
                    settings.limits,
                );
                RealtimeProviderConfig::VertexLive(Box::new(config))
            }
        }))
    }
}

// vertex_realtime_config asks the catalog for the region a model runs in (B1365)
impl VertexRegionPolicy for ProviderRealtimeConfigs {
    fn region_for(&self, catalog: &ModelCatalog, model: &str, configured: Option<&str>) -> String {
        select_region(catalog, model, configured).region
    }
}
