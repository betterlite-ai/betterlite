use crate::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use secrecy::SecretString;

pub use crate::providers::vertex::thinking::gemini_thinking_settings::GeminiThinkingSettings;

// The module-level values _complete_vertex_ai and _complete_vertex_ai_beta fall back to, resolved once at load.
#[derive(Clone, Debug, Default)]
pub struct VertexDispatchSettings {
    pub project: Option<String>,
    pub location: Option<String>,
    pub credentials: Option<Box<ConfiguredCredentials>>,
    // litellm_settings.api_base, which both entries read as litellm.api_base
    pub generic_api_base: Option<String>,
    pub vertex_api_base: Option<String>,
    pub gemini_api_base: Option<String>,
    // litellm_settings.api_key, which only the beta entry reads as litellm.api_key
    pub generic_api_key: Option<SecretString>,
    // get_api_key_from_env: GOOGLE_API_KEY, then GEMINI_API_KEY
    pub environment_key: Option<SecretString>,
    pub palm_api_key: Option<SecretString>,
    // B1309's environment-backed reasoning budgets, which LiteLLM reads once at import
    pub thinking: GeminiThinkingSettings,
}
