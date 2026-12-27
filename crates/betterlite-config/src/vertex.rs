use secrecy::SecretString;

// the budgets follow LiteLLM's constants order: minimal, minimal-flash, minimal-pro, minimal-flash-lite, low, medium, high, disable
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GeminiThinkingSettings {
    pub budgets: [i64; 8],
    pub default_thinking_level_low: bool,
}

// The module-level values _complete_vertex_ai and _complete_vertex_ai_beta fall back to, resolved once at load; each chat reads its get_secret names per call.
#[derive(Clone, Debug, Default)]
pub struct VertexDispatchSettings {
    // litellm.vertex_project and litellm.vertex_location; both entries read them before their environment name
    pub project: Option<String>,
    pub location: Option<String>,
    // litellm_settings.api_base, which both entries read as litellm.api_base
    pub generic_api_base: Option<String>,
    // the load-time GEMINI_API_BASE the studio image, edit, transcription and embedding calls read; the chat selection never does
    pub gemini_api_base: Option<String>,
    // litellm_settings.api_key, which only the beta entry reads as litellm.api_key
    pub generic_api_key: Option<SecretString>,
    // the load-time GOOGLE_API_KEY, then GEMINI_API_KEY, for the same studio calls; the chat selection never reads it
    pub environment_key: Option<SecretString>,
    // B1309's environment-backed reasoning budgets, which LiteLLM reads once at import
    pub thinking: GeminiThinkingSettings,
}
