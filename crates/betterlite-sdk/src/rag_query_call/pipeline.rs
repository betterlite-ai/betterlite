use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::call_context::CallContext;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::call_setup::correlation::ChatStream;
use crate::call_wrapper::state::LoggingHandle;
use crate::rag_query_call::chunks::{self, ModelAnswer};
use crate::rag_query_call::error::RagQueryError;
use crate::rag_query_call::params::{RetrievalConfig, SearchParams, build_search_params};
use crate::rag_query_call::pipeline::billing::{SubCalls, settle};
use crate::rag_query_call::pipeline::stages;
use crate::router_completion::RouterCompletion;
use crate::router_completion::types::RouterStream;

mod billing;
pub mod native;
mod stages;
#[cfg(test)]
mod tests;

// The aquery arguments: retrieval config, store params, leftover request fields and the router.
pub struct QueryRequest {
    pub model: String,
    pub messages: Json,
    pub retrieval_config: JsonObject,
    pub rerank: Option<JsonObject>,
    pub stream: bool,
    pub vector_store_params: Option<JsonObject>,
    pub extras: JsonObject,
    pub router: Option<Arc<RouterCompletion>>,
    pub logging: Option<LoggingHandle>,
}

pub enum QueryAnswer {
    Response(ModelAnswer),
    ChatStream(ChatStream),
    RouterStream(Box<dyn RouterStream>),
    ResponsesStream(Json),
}

pub struct SearchStepCall<'call> {
    pub vector_store_id: &'call str,
    pub query: &'call str,
    pub max_num_results: Option<i64>,
    pub custom_llm_provider: Option<&'call str>,
    pub params: &'call SearchParams,
}

pub struct RerankStepCall<'call> {
    pub model: &'call str,
    pub query: &'call str,
    pub documents: Vec<RerankDocument>,
    pub top_n: Option<i64>,
}

pub struct CompletionStepCall<'call> {
    pub model: &'call str,
    pub messages: &'call [Json],
    pub stream: bool,
    pub extras: &'call JsonObject,
    pub router: Option<&'call RouterCompletion>,
    pub logging: Option<&'call LoggingHandle>,
}

// The five effects _execute_query_pipeline performs; the production implementation is native.rs.
#[async_trait]
pub trait QuerySteps<Metadata: Sync = (), Client: Sync = ()>: Send + Sync {
    async fn search(
        &self,
        context: &CallContext<'_, Metadata, Client>,
        call: &SearchStepCall<'_>,
    ) -> Result<VectorStoreSearchResponse, RagQueryError>;

    fn search_cost(
        &self,
        provider: &str,
        model: Option<&str>,
        response: &VectorStoreSearchResponse,
    ) -> Option<GenericCostResult>;

    async fn rerank(
        &self,
        context: &CallContext<'_, Metadata, Client>,
        call: &RerankStepCall<'_>,
    ) -> Result<RerankResponse, RagQueryError>;

    async fn complete(
        &self,
        context: &CallContext<'_, Metadata, Client>,
        call: &CompletionStepCall<'_>,
    ) -> Result<QueryAnswer, RagQueryError>;

    fn add_extra_cost(&self, logging: Option<&LoggingHandle>, cost: Decimal);
}

pub async fn run_query<Metadata: Sync, Client: Sync>(
    steps: &dyn QuerySteps<Metadata, Client>,
    context: &CallContext<'_, Metadata, Client>,
    request: QueryRequest,
) -> Result<QueryAnswer, RagQueryError> {
    let query = stages::query_text(&request.messages)?;
    let config = RetrievalConfig::from_fields(&request.retrieval_config)?;
    let mut extras = request.extras;
    let top_level_filters = extras.shift_remove("filters");
    let params = build_search_params(
        &config,
        top_level_filters.as_ref(),
        &extras,
        request.vector_store_params.as_ref(),
    )?;
    let child = context.child(Uuid::new_v4());
    let search = stages::search_step(steps, &child, &config, &query, &params).await?;
    let search_cost = stages::search_price(steps, &config, &search);
    let (rerank, rerank_cost) =
        stages::rerank_step(steps, &child, request.rerank.as_ref(), &search, &query).await?;
    let context_parts = stages::context_chunks(&search, rerank.as_ref())?;
    let context_message = chunks::build_context_message(&context_parts);
    let messages = stages::with_context_message(&request.messages, context_message)?;
    let answer = steps
        .complete(
            &child,
            &CompletionStepCall {
                model: &request.model,
                messages: &messages,
                stream: request.stream,
                extras: &extras,
                router: request.router.as_deref(),
                logging: request.logging.as_ref(),
            },
        )
        .await?;
    let sub_calls = SubCalls {
        search: &search,
        rerank: rerank.as_ref(),
        cost: search_cost.saturating_add(rerank_cost),
        logging: request.logging.as_ref(),
    };
    settle(steps, answer, request.stream, &sub_calls)
}
