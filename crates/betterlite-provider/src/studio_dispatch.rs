use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::openai_base_config::CatalogCapabilities;

use crate::operation::{OperationError, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::vertex_dispatch::VertexAi;

pub(super) mod embedding;
pub mod file_search;
pub mod files;
pub mod media;
pub mod native;
mod tests;

// The slug LiteLLM's get_llm_provider strips off a gemini/ model_list entry; the chat dispatch reads it as the Studio marker.
pub const MODEL_PREFIX: &str = "gemini/";

// B010 registered the unit adapter; Studio chat runs through B031's beta entry and Studio embeddings through B1341.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gemini;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GeminiRequest;

pub struct GeminiResult;

// the Studio work a prepared Gemini call carries, and the slot decode reads its typed reply from
#[derive(Debug, Clone)]
pub struct GeminiPrepared {
    embedding: embedding::PreparedEmbedding,
}

impl Adapter for Gemini {
    const NAME: &'static str = "gemini";

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        if let OperationRequest::VertexAi(_) = request {
            return VertexAi.prepare(request, deployment, catalog);
        }
        let OperationRequest::Embedding(embedding) = request else {
            return Err(OperationError::UnavailableAdapter {
                provider: String::from(Self::NAME),
            });
        };
        Ok(PreparedRequest::Gemini(GeminiPrepared {
            embedding: embedding::prepare(embedding, deployment)?,
        }))
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        if let PreparedRequest::VertexAi(_) = prepared {
            return VertexAi.execute(client, prepared, deployment).await;
        }
        let PreparedRequest::Gemini(gemini) = prepared else {
            return Err(OperationError::UnavailableAdapter {
                provider: String::from(Self::NAME),
            });
        };
        embedding::execute(&gemini.embedding, client).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        if let PreparedRequest::VertexAi(_) = prepared {
            return VertexAi.decode(prepared, upstream);
        }
        let PreparedRequest::Gemini(gemini) = prepared else {
            return Err(OperationError::UnavailableAdapter {
                provider: String::from(Self::NAME),
            });
        };
        embedding::decode(&gemini.embedding, upstream)
    }
}
