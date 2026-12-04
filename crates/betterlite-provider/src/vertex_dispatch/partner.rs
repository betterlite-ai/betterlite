use std::collections::BTreeMap;

use betterlite_core::vertex_completion_dispatch::{Resolution, Route};
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatFailure, VertexChatRequest,
};
use http::HeaderMap;

use crate::vertex_partner_dispatch::{
    VertexPartnerInput, VertexPartnerResult, VertexPartnerRoute, completion,
};

use super::convert;
use super::frames;
use super::gemini::provider_failure;
use super::runtime::{VertexChatRuntime, encode};

// B032's partner, Gemma and Model Garden operations, given the deployment's resolved project and credentials
pub(crate) async fn dispatch<Fetch>(
    runtime: &VertexChatRuntime<Fetch>,
    request: &VertexChatRequest,
    resolution: Resolution,
) -> Result<VertexChatAnswer, VertexChatFailure> {
    let input = VertexPartnerInput {
        route: route(resolution.route)?,
        model: request.model.clone(),
        messages: request.request.messages.clone(),
        optional_params: convert::object(&resolution.optional_params).map_err(encode)?,
        litellm_params: convert::object(&resolution.litellm_params).map_err(encode)?,
        vertex_credentials: resolution
            .credentials
            .as_ref()
            .map(convert::credential_json),
        vertex_project: resolution.project.clone(),
        vertex_location: resolution.location.clone(),
        api_base: resolution.api_base.clone(),
        extra_headers: BTreeMap::new(),
        timeout: Some(request.timeout),
    };
    match completion(input, &runtime.catalog, &runtime.partner).await {
        Ok(VertexPartnerResult::Chat(response)) => Ok(VertexChatAnswer::Complete {
            body: serde_json::to_vec(&response).map_err(encode)?,
            headers: HeaderMap::new(),
        }),
        Ok(VertexPartnerResult::Stream(stream)) => Ok(VertexChatAnswer::Stream {
            frames: frames::bridge(stream),
            headers: HeaderMap::new(),
        }),
        Ok(VertexPartnerResult::Text(_)) => Err(VertexChatFailure::Unsupported {
            operation: "codestral text completion",
        }),
        Ok(VertexPartnerResult::Count(_)) => Err(VertexChatFailure::Unsupported {
            operation: "count_tokens",
        }),
        Err(error) => Err(provider_failure(&error)),
    }
}

const fn route(route: Route) -> Result<VertexPartnerRoute, VertexChatFailure> {
    match route {
        Route::Partner => Ok(VertexPartnerRoute::Partner),
        Route::Gemma => Ok(VertexPartnerRoute::Gemma),
        Route::ModelGarden => Ok(VertexPartnerRoute::ModelGarden),
        Route::Gemini | Route::AgentEngine | Route::Legacy => Err(VertexChatFailure::Unsupported {
            operation: "vertex_ai partner completion",
        }),
    }
}
