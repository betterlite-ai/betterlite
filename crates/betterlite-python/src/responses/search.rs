use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::responses_file_search_loop::ports::{SearchRequest, VectorStoreSearches};
use betterlite_core::api::vector_search_execution::config::Params;
use betterlite_error::error::class_message;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_sdk::rag_query_call::params::SearchParams;
use betterlite_sdk::rag_query_call::pipeline::SearchStepCall;
use betterlite_sdk::rag_query_call::pipeline::native::VectorStoreSearch as _;

use super::session::SessionState;

// B947's file-search leg over the Python session's own RAG stack.
pub(crate) struct SessionSearches {
    pub(crate) state: Arc<SessionState>,
}

#[derive(Debug, thiserror::Error)]
#[error("the vector store search failed: {message}")]
pub(crate) struct SearchFailure {
    message: String,
}

#[async_trait]
impl VectorStoreSearches for SessionSearches {
    type Error = SearchFailure;

    // LiteLLM's two-argument vs_main.asearch(vector_store_id=..., query=...), the store id and query alone
    #[cfg_attr(test, mutants::skip)]
    async fn asearch(
        &self,
        request: SearchRequest<'_>,
    ) -> Result<VectorStoreSearchResponse, SearchFailure> {
        let params = SearchParams {
            fields: Params::new(),
        };
        let call = SearchStepCall {
            vector_store_id: request.vector_store_id,
            query: request.query,
            max_num_results: None,
            custom_llm_provider: None,
            params: &params,
        };
        self.state
            .searches
            .search(&call)
            .await
            .map_err(|error| SearchFailure {
                message: class_message(&error),
            })
    }
}
