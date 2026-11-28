use betterlite_core::api::media_relay_logging::routes::{
    is_deepgram_listen_route, is_fal_ai_route,
};
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;

use super::predicates::{
    is_gemini_route, is_openai_route, is_supported_openai_endpoint, is_tinyfish_route,
    is_vertex_route,
};

// LiteLLM's provider handlers in the order its elif chain tests them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderBranch {
    Gemini,
    Vertex,
    Anthropic,
    Cohere,
    OpenAi,
    Cursor,
    ComprehendMedical,
    Tinyfish,
    AzureSpeech,
    Transcribe,
    Typesafe,
    VertexAiLive,
    DeepgramListen,
    FalAi,
}

// The branch names LiteLLM's handler classes record and the oracle cases compare.
#[must_use]
pub const fn branch_name(branch: ProviderBranch) -> &'static str {
    match branch {
        ProviderBranch::Gemini => "gemini",
        ProviderBranch::Vertex => "vertex",
        ProviderBranch::Anthropic => "anthropic",
        ProviderBranch::Cohere => "cohere",
        ProviderBranch::OpenAi => "openai",
        ProviderBranch::Cursor => "cursor",
        ProviderBranch::ComprehendMedical => "comprehend_medical",
        ProviderBranch::Tinyfish => "tinyfish",
        ProviderBranch::AzureSpeech => "azure_speech",
        ProviderBranch::Transcribe => "transcribe",
        ProviderBranch::Typesafe => "typesafe",
        ProviderBranch::VertexAiLive => "vertex_ai_live",
        ProviderBranch::DeepgramListen => "deepgram_listen",
        ProviderBranch::FalAi => "fal_ai",
    }
}

// LiteLLM's normalize_llm_passthrough_logging_payload elif chain: the first match wins, and the body never changes it.
#[must_use]
pub fn select_provider_branch(
    url_route: &str,
    custom_llm_provider: Option<&str>,
) -> Option<ProviderBranch> {
    if is_gemini_route(url_route, custom_llm_provider) {
        return Some(ProviderBranch::Gemini);
    }
    if is_vertex_route(url_route) {
        return Some(ProviderBranch::Vertex);
    }
    if PassThroughEndpointLogging::is_anthropic_route(url_route) {
        return Some(ProviderBranch::Anthropic);
    }
    if PassThroughEndpointLogging::is_cohere_route(url_route) {
        return Some(ProviderBranch::Cohere);
    }
    if is_openai_route(url_route) && is_supported_openai_endpoint(url_route) {
        return Some(ProviderBranch::OpenAi);
    }
    if PassThroughEndpointLogging::is_cursor_route(url_route, custom_llm_provider) {
        return Some(ProviderBranch::Cursor);
    }
    if PassThroughEndpointLogging::is_comprehend_medical_route(custom_llm_provider) {
        return Some(ProviderBranch::ComprehendMedical);
    }
    if is_tinyfish_route(url_route, custom_llm_provider) {
        return Some(ProviderBranch::Tinyfish);
    }
    if PassThroughEndpointLogging::is_azure_speech_route(custom_llm_provider) {
        return Some(ProviderBranch::AzureSpeech);
    }
    if PassThroughEndpointLogging::is_transcribe_route(custom_llm_provider) {
        return Some(ProviderBranch::Transcribe);
    }
    if PassThroughEndpointLogging::is_typesafe_route(custom_llm_provider)
        || PassThroughEndpointLogging::is_openrouter_decisions_route(url_route, custom_llm_provider)
    {
        return Some(ProviderBranch::Typesafe);
    }
    if PassThroughEndpointLogging::is_vertex_ai_live_route(url_route) {
        return Some(ProviderBranch::VertexAiLive);
    }
    if is_deepgram_listen_route(url_route) {
        return Some(ProviderBranch::DeepgramListen);
    }
    if is_fal_ai_route(url_route, custom_llm_provider) {
        return Some(ProviderBranch::FalAi);
    }
    None
}
