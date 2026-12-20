use betterlite_core::vertex_completion_dispatch::Route;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::chat::deployment::vertex::{
    VertexChatFailure, VertexEntry, VertexRejection,
};
use betterlite_vertex::model_policy::route::{RouteParams, get_vertex_ai_model_route};
use betterlite_vertex::model_urls::route::VertexModelRoute;

const BASE_MODEL: &str = "base_model";
const API_BASE: &str = "api_base";

// B1306 owns the classifier; the beta entry skips it, since main.py's beta function never asks for a route.
pub(crate) fn select_route(
    entry: VertexEntry,
    model: &str,
    litellm_params: &Extra,
) -> Result<Route, VertexChatFailure> {
    if entry == VertexEntry::Beta {
        return Ok(Route::Gemini);
    }
    let base_model = match litellm_params.get(BASE_MODEL) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null) | None => None,
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            tracing::warn!(model, "the vertex dispatch rejected the call");
            return Err(VertexChatFailure::Rejected {
                status: 400,
                kind: VertexRejection::Body,
                message: String::from("the base_model option must be a string"),
            });
        }
    };
    // only a base the deployment or the request actually wrote takes the numeric endpoint to the Gemini path
    let api_base = match litellm_params.get(API_BASE) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(_) | None => None,
    };
    Ok(core_route(get_vertex_ai_model_route(
        model,
        &RouteParams {
            base_model,
            api_base,
        },
    )))
}

// main.py hands B1306's route to the same six branches this composition installs.
const fn core_route(route: VertexModelRoute) -> Route {
    match route {
        VertexModelRoute::Gemini => Route::Gemini,
        VertexModelRoute::PartnerModels => Route::Partner,
        // BGE and the plain non-Gemini names reach vertex_ai_non_gemini, and so would the unused OpenAI-compatible value
        VertexModelRoute::Bge | VertexModelRoute::NonGemini | VertexModelRoute::OpenAi => {
            Route::Legacy
        }
        VertexModelRoute::Gemma => Route::Gemma,
        VertexModelRoute::ModelGarden => Route::ModelGarden,
        VertexModelRoute::AgentEngine => Route::AgentEngine,
    }
}
