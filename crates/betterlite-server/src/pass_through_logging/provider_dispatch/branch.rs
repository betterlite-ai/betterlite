use betterlite_core::api::media_relay_logging::routes::{
    is_deepgram_listen_route, is_fal_ai_route,
};
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging as EndpointLogging;

use super::predicates::{
    is_gemini_route, is_openai_route, is_supported_openai_endpoint, is_tinyfish_route,
    is_vertex_route,
};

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
const BRANCH_ORDER: [ProviderBranch; 14] = [
    ProviderBranch::Gemini,
    ProviderBranch::Vertex,
    ProviderBranch::Anthropic,
    ProviderBranch::Cohere,
    ProviderBranch::OpenAi,
    ProviderBranch::Cursor,
    ProviderBranch::ComprehendMedical,
    ProviderBranch::Tinyfish,
    ProviderBranch::AzureSpeech,
    ProviderBranch::Transcribe,
    ProviderBranch::Typesafe,
    ProviderBranch::VertexAiLive,
    ProviderBranch::DeepgramListen,
    ProviderBranch::FalAi,
];

#[must_use]
pub fn select_provider_branch(
    url_route: &str,
    custom_llm_provider: Option<&str>,
) -> Option<ProviderBranch> {
    BRANCH_ORDER.into_iter().find(|branch| match *branch {
        ProviderBranch::Gemini => is_gemini_route(url_route, custom_llm_provider),
        ProviderBranch::Vertex => is_vertex_route(url_route),
        ProviderBranch::Anthropic => EndpointLogging::is_anthropic_route(url_route),
        ProviderBranch::Cohere => EndpointLogging::is_cohere_route(url_route),
        ProviderBranch::OpenAi => {
            is_openai_route(url_route) && is_supported_openai_endpoint(url_route)
        }
        ProviderBranch::Cursor => EndpointLogging::is_cursor_route(url_route, custom_llm_provider),
        ProviderBranch::ComprehendMedical => {
            EndpointLogging::is_comprehend_medical_route(custom_llm_provider)
        }
        ProviderBranch::Tinyfish => is_tinyfish_route(url_route, custom_llm_provider),
        ProviderBranch::AzureSpeech => EndpointLogging::is_azure_speech_route(custom_llm_provider),
        ProviderBranch::Transcribe => EndpointLogging::is_transcribe_route(custom_llm_provider),
        ProviderBranch::Typesafe => {
            EndpointLogging::is_typesafe_route(custom_llm_provider)
                || EndpointLogging::is_openrouter_decisions_route(url_route, custom_llm_provider)
        }
        ProviderBranch::VertexAiLive => EndpointLogging::is_vertex_ai_live_route(url_route),
        ProviderBranch::DeepgramListen => is_deepgram_listen_route(url_route),
        ProviderBranch::FalAi => is_fal_ai_route(url_route, custom_llm_provider),
    })
}
