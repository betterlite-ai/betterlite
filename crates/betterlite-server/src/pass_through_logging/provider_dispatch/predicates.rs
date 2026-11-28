use betterlite_core::openai_classification::is_openai_compatible_url;
// ast-grep-ignore: no-long-names - B3635's fixed predicate name
use betterlite_core::openai_pricing::route_predicates::is_openai_chat_completions_route;
// ast-grep-ignore: no-long-names - B3635's fixed predicate name
use betterlite_core::openai_pricing::route_predicates::is_openai_image_generation_route;
use betterlite_core::openai_pricing::route_predicates::{
    is_openai_embeddings_route, is_openai_image_editing_route, is_openai_responses_route,
};
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use betterlite_vertex::vertex_relay_metadata::routes::{
    is_interactions_route, is_vertex_interactions_route,
};

use crate::pass_through_logging::tinyfish::is_tinyfish_agent_url;

// LiteLLM's is_vertex_route: a colon-prefixed method, a bare resource, or a Vertex interactions path.
#[must_use]
pub fn is_vertex_route(url_route: &str) -> bool {
    let method = PassThroughEndpointLogging::TRACKED_VERTEX_METHOD_ROUTES
        .iter()
        .any(|tracked| url_route.contains(&format!(":{tracked}")));
    let resource = PassThroughEndpointLogging::TRACKED_VERTEX_RESOURCE_ROUTES
        .iter()
        .any(|tracked| url_route.contains(tracked));
    method || resource || is_vertex_interactions_route(url_route)
}

// LiteLLM's is_gemini_route: the provider must be exactly "gemini" before the route is read.
#[must_use]
pub fn is_gemini_route(url_route: &str, custom_llm_provider: Option<&str>) -> bool {
    if custom_llm_provider != Some("gemini") {
        return false;
    }
    let tracked = PassThroughEndpointLogging::TRACKED_GEMINI_ROUTES
        .iter()
        .any(|tracked| url_route.contains(tracked));
    is_interactions_route(url_route) || tracked
}

// LiteLLM's is_openai_route: an empty route is never OpenAI, and the host test keeps Azure Speech out.
#[must_use]
pub fn is_openai_route(url_route: &str) -> bool {
    if url_route.is_empty() {
        return false;
    }
    is_openai_compatible_url(url_route)
}

// LiteLLM's _is_supported_openai_endpoint: only the five endpoints the OpenAI handler knows.
#[must_use]
pub fn is_supported_openai_endpoint(url_route: &str) -> bool {
    // ast-grep-ignore: no-long-names - B3635's fixed predicate name
    is_openai_chat_completions_route(url_route)
        // ast-grep-ignore: no-long-names - B3635's fixed predicate name
        || is_openai_image_generation_route(url_route)
        || is_openai_embeddings_route(url_route)
        || is_openai_image_editing_route(url_route)
        || is_openai_responses_route(url_route)
}

// LiteLLM's is_tinyfish_route: the provider name, or a request against the resolved agent host.
#[must_use]
pub fn is_tinyfish_route(url_route: &str, custom_llm_provider: Option<&str>) -> bool {
    if custom_llm_provider == Some("tinyfish") {
        return true;
    }
    is_tinyfish_agent_url(url_route)
}
