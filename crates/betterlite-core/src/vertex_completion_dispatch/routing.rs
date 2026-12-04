use betterlite_models::decisions::{Extra, Json};

use super::aliases::truthy;
use super::{Entry, Route, VertexCompletionDispatchError};

const BASE_MODEL: &str = "base_model";
const API_BASE: &str = "api_base";
const AGENT_ENGINE_MARKER: &str = "agent_engine/";

// get_vertex_ai_model_route's partner prefixes, checked before every model-name route
pub(super) const PARTNER_PREFIXES: [&str; 12] = [
    "meta/",
    "deepseek-ai",
    "mistral",
    "codestral",
    "jamba",
    "claude",
    "qwen",
    "openai/gpt-oss-",
    "minimaxai/",
    "moonshotai/",
    "zai-org/",
    "google/gemma-",
];

pub(super) fn route_for(
    entry: Entry,
    model: &str,
    litellm_params: &Extra,
) -> Result<Route, VertexCompletionDispatchError> {
    match entry {
        Entry::Beta => Ok(Route::Gemini),
        Entry::Normal => route(model, litellm_params),
    }
}

fn route(model: &str, litellm_params: &Extra) -> Result<Route, VertexCompletionDispatchError> {
    if overrides_with_gemini(litellm_params)? {
        return Ok(Route::Gemini);
    }
    let endpoint = is_digits(model) && litellm_params.get(API_BASE).is_some_and(truthy);
    Ok(named_route(model, endpoint))
}

fn named_route(model: &str, endpoint: bool) -> Route {
    if model.contains(AGENT_ENGINE_MARKER) {
        return Route::AgentEngine;
    }
    if endpoint {
        return Route::Gemini;
    }
    if PARTNER_PREFIXES
        .iter()
        .any(|prefix| model.starts_with(prefix))
    {
        return Route::Partner;
    }
    if model.contains("bge/") || model.to_lowercase().contains("bge") {
        return Route::Legacy;
    }
    if model.contains("gemma/") {
        return Route::Gemma;
    }
    if model.contains("openai") || model.starts_with("xai/") {
        return Route::ModelGarden;
    }
    if model.contains("gemini") {
        return Route::Gemini;
    }
    Route::Legacy
}

// a base_model that names gemini overrides every model-name route, as the router's check runs first
fn overrides_with_gemini(litellm_params: &Extra) -> Result<bool, VertexCompletionDispatchError> {
    let Some(value) = litellm_params
        .get(BASE_MODEL)
        .filter(|value| **value != Json::Null)
    else {
        return Ok(false);
    };
    let Json::Text(base_model) = value else {
        return Err(VertexCompletionDispatchError::TextOption {
            field: String::from(BASE_MODEL),
        });
    };
    Ok(base_model.contains("gemini"))
}

// Python's str.isdigit over ASCII digits; a numeric endpoint id reaches the HTTP Gemini path with its own base
fn is_digits(model: &str) -> bool {
    !model.is_empty() && model.bytes().all(|byte| byte.is_ascii_digit())
}
