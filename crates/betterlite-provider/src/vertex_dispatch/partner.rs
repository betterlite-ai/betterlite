use betterlite_core::vertex_completion_dispatch::{Resolution, Route};
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatFailure, VertexChatRequest, VertexRejection,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::model_policy::error::VertexAiError;
use http::HeaderMap;
use indexmap::IndexMap;

use crate::vertex_partner_dispatch::error::{
    VertexPartnerCompletionError, VertexPartnerPrepareError,
};
use crate::vertex_partner_dispatch::{
    VertexPartnerInput, VertexPartnerResult, VertexPartnerRoute, completion,
};

use super::convert::credential_json;
use super::error::warn_rejection;
use super::frames;
use super::gemini::provider_failure;
use super::runtime::VertexChatRuntime;

// B032's partner, Gemma and Model Garden operations, given the deployment's resolved project and credentials
pub(crate) async fn dispatch<Fetch>(
    runtime: &VertexChatRuntime<Fetch>,
    request: &VertexChatRequest,
    resolution: Resolution,
    client: &ProxiedClient,
) -> Result<VertexChatAnswer, VertexChatFailure>
where
    Fetch: Send + Sync,
{
    let entries = request.request.supplied_header_entries()?;
    let mut litellm_params: Object =
        serde_json::from_value(serde_json::to_value(&resolution.litellm_params)?)?;
    // The partner handler takes a sorted map, so keep the caller's key order alongside it without copying credentials.
    let names = entries.keys().collect::<Vec<_>>();
    litellm_params.insert(String::from("header_order"), serde_json::to_value(names)?);
    let text = request.request.text_headers.as_deref();
    let input = VertexPartnerInput {
        route: route(resolution.route)?,
        model: request.model.clone(),
        messages: request.request.messages.clone(),
        optional_params: serde_json::from_value(serde_json::to_value(resolution.optional_params)?)?,
        litellm_params,
        vertex_credentials: resolution.credentials.as_ref().map(credential_json),
        vertex_project: resolution.project.clone(),
        vertex_location: resolution.location.clone(),
        api_base: resolution.api_base.clone(),
        text_headers: text.map_or_else(IndexMap::new, |headers| headers.merged.clone()),
        extra_headers: entries.into_iter().collect(),
        timeout: Some(request.timeout),
    };
    let snapshot = runtime.capabilities.catalog.load();
    let pending = completion(input, snapshot, &runtime.partner, client);
    answer(Box::pin(pending).await.map_err(failure)?)
}

fn answer(result: VertexPartnerResult) -> Result<VertexChatAnswer, VertexChatFailure> {
    match result {
        VertexPartnerResult::Chat(response) => Ok(VertexChatAnswer::Complete {
            body: serde_json::to_vec(&response)?,
            headers: HeaderMap::new(),
        }),
        VertexPartnerResult::Stream(stream) => Ok(VertexChatAnswer::Stream {
            frames: frames::bridge(stream),
            headers: HeaderMap::new(),
        }),
        VertexPartnerResult::Text(_) => Err(VertexChatFailure::Unsupported {
            operation: "codestral text completion",
        }),
        VertexPartnerResult::Count(_) => Err(VertexChatFailure::Unsupported {
            operation: "count_tokens",
        }),
    }
}

// A completion's typed cause reaches the client with its kind; only the provider's own answer stays a provider failure
pub(super) fn failure(error: VertexPartnerCompletionError) -> VertexChatFailure {
    match error {
        VertexPartnerCompletionError::Execute(vertex) => provider_failure(&vertex),
        VertexPartnerCompletionError::Configured(source) => {
            warn_rejection(&source);
            VertexChatFailure::Rejected {
                status: 500,
                kind: VertexRejection::Credentials,
                message: source.to_string(),
            }
        }
        VertexPartnerCompletionError::Credentials(source) => {
            warn_rejection(&source);
            VertexChatFailure::Rejected {
                status: 500,
                kind: VertexRejection::Credentials,
                message: source.to_string(),
            }
        }
        VertexPartnerCompletionError::Prepare(VertexPartnerPrepareError::Flag(source)) => {
            prepare_rejection(source, VertexRejection::Flag)
        }
        VertexPartnerCompletionError::Prepare(VertexPartnerPrepareError::Model(source)) => {
            prepare_rejection(source, VertexRejection::Catalog)
        }
        VertexPartnerCompletionError::Prepare(VertexPartnerPrepareError::Target(source)) => {
            prepare_rejection(source, VertexRejection::Target)
        }
    }
}

fn prepare_rejection(vertex: VertexAiError, kind: VertexRejection) -> VertexChatFailure {
    warn_rejection(&vertex);
    VertexChatFailure::Rejected {
        status: vertex.status_code,
        kind,
        message: vertex.message,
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
