use betterlite_env::EnvError;
use secrecy::ExposeSecret as _;

use crate::loader::EnvironmentLookup;
use crate::rag::document::chunking::{DEFAULT_CHUNK_OVERLAP, DEFAULT_CHUNK_SIZE};
use crate::sections::Sections;
use crate::types::LiteLlmSettings;
use crate::vertex::VertexDispatchSettings;

pub(crate) mod dispatch;
pub(crate) mod embeddings;
pub(crate) mod images;
pub(crate) mod thinking;

const DEFER_SETUP_VARIABLE: &str = "LITELLM_GEMINI_LIVE_DEFER_SETUP";
const DEFAULT_CHUNK_SIZE_ENV: &str = "DEFAULT_CHUNK_SIZE";
const DEFAULT_CHUNK_OVERLAP_ENV: &str = "DEFAULT_CHUNK_OVERLAP";

pub(crate) fn gemini_live_defer_setup(
    configured: Option<bool>,
    lookup: &dyn EnvironmentLookup,
) -> bool {
    // LiteLLM lowercases the value and compares it to "true" without trimming
    configured.unwrap_or_else(|| {
        lookup
            .lookup(DEFER_SETUP_VARIABLE)
            .is_some_and(|value| value.to_lowercase() == "true")
    })
}

#[expect(
    clippy::multiple_inherent_impl,
    reason = "Each provider keeps its settings resolver beside its own module; google_pse holds the first impl"
)]
impl Sections {
    // LiteLLM reads int(os.getenv(name, default)) once at import; the loader reads each value per load
    pub fn vertex_rag_chunk_defaults(
        lookup: &dyn EnvironmentLookup,
    ) -> Result<(i64, i64), EnvError> {
        Ok((
            number_setting(lookup, DEFAULT_CHUNK_SIZE_ENV, DEFAULT_CHUNK_SIZE)?,
            number_setting(lookup, DEFAULT_CHUNK_OVERLAP_ENV, DEFAULT_CHUNK_OVERLAP)?,
        ))
    }

    // the module globals both Vertex completion entries read; their get_secret names are read per call by the chat
    pub fn vertex_dispatch_settings(
        &self,
        lookup: &dyn EnvironmentLookup,
    ) -> Result<VertexDispatchSettings, EnvError> {
        let sdk = &self.resource_sdk_settings;
        Ok(VertexDispatchSettings {
            // litellm.vertex_project and litellm.vertex_location; Python's or chain reads an empty one as unset
            project: sdk.vertex_project.clone().filter(|text| !text.is_empty()),
            location: sdk.vertex_location.clone().filter(|text| !text.is_empty()),
            generic_api_base: sdk.api_base.clone().filter(|text| !text.is_empty()),
            // the studio media and embedding calls still read GEMINI_API_BASE and the Studio key at load
            gemini_api_base: lookup
                .lookup("GEMINI_API_BASE")
                .filter(|text| !text.is_empty()),
            generic_api_key: sdk
                .api_key
                .clone()
                .filter(|key| !key.expose_secret().is_empty()),
            environment_key: self.studio_identity.environment_key.clone(),
            // litellm_settings.enable_gemini_default_thinking_level_low, the module global the Gemini 3 thinking map reads
            thinking: LiteLlmSettings::gemini_thinking_settings(
                self.vertex_embedding_dispatch.default_thinking_level_low,
                lookup,
            )?,
        })
    }
}

// the thinking module's env_number is private to that module, which this task cannot edit
fn number_setting(
    lookup: &dyn EnvironmentLookup,
    name: &str,
    default: i64,
) -> Result<i64, EnvError> {
    let Some(text) = lookup.lookup(name) else {
        return Ok(default);
    };
    Ok(betterlite_env::number::<i64>(name, &text)?.unwrap_or(default))
}
