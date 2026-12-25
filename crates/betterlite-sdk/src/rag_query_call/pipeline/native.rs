use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_context::call_context::CallContext;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use rust_decimal::Decimal;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::rag_query_call::chunks::ModelAnswer;
use crate::rag_query_call::error::RagQueryError;
use crate::rag_query_call::pipeline::{
    CompletionStepCall, QueryAnswer, QuerySteps, RerankStepCall, SearchStepCall,
};
use crate::router_completion::RouterCompletion;
use crate::router_completion::types::{AsyncAnswer, RouterError};

const ADDITIONAL_COST_KEY: &str = "additional_response_cost";
const MODEL_KEY: &str = "model";
const MESSAGES_KEY: &str = "messages";
const STREAM_KEY: &str = "stream";

// B1064's asearch as a seam, since SdkDeps is built where the vector store stack lives.
#[async_trait]
pub trait VectorStoreSearch: Send + Sync {
    async fn search(
        &self,
        call: &SearchStepCall<'_>,
    ) -> Result<VectorStoreSearchResponse, ErrorClass>;
}

// B1014's arerank, passed in for the same reason.
#[async_trait]
pub trait VectorStoreRerank: Send + Sync {
    async fn rerank(&self, call: &RerankStepCall<'_>) -> Result<RerankResponse, ErrorClass>;
}

// B1686's vector_store_search_cost, priced where the lookup, the policy and the clock live.
pub trait VectorStoreCost: Send + Sync {
    fn search_cost(
        &self,
        provider: &str,
        model: Option<&str>,
        response: &VectorStoreSearchResponse,
    ) -> Option<GenericCostResult>;
}

// Router.acompletion as a seam, so a test can answer without building a full RouterCompletion.
#[async_trait]
pub trait RouterAnswers: Send + Sync {
    async fn answer(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError>;
}

#[async_trait]
impl RouterAnswers for RouterCompletion {
    async fn answer(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        self.acompletion(request, None, None).await
    }
}

// The production QuerySteps: the three seams above, AsyncCompletionTarget and the router.
pub struct NativeQuerySteps<'steps> {
    pub search: &'steps dyn VectorStoreSearch,
    pub rerank: &'steps dyn VectorStoreRerank,
    pub pricing: &'steps dyn VectorStoreCost,
    pub completion: &'steps dyn CallTarget,
}

#[async_trait]
impl<Metadata: Sync, Client: Sync> QuerySteps<Metadata, Client> for NativeQuerySteps<'_> {
    async fn search(
        &self,
        _context: &CallContext<'_, Metadata, Client>,
        call: &SearchStepCall<'_>,
    ) -> Result<VectorStoreSearchResponse, RagQueryError> {
        match self.search.search(call).await {
            Ok(found) => Ok(found),
            Err(class) => Err(RagQueryError::Step { class }),
        }
    }

    fn search_cost(
        &self,
        provider: &str,
        model: Option<&str>,
        response: &VectorStoreSearchResponse,
    ) -> Option<GenericCostResult> {
        self.pricing.search_cost(provider, model, response)
    }

    async fn rerank(
        &self,
        _context: &CallContext<'_, Metadata, Client>,
        call: &RerankStepCall<'_>,
    ) -> Result<RerankResponse, RagQueryError> {
        let reranked = self.rerank.rerank(call).await;
        let answer = reranked.map_err(|error| RagQueryError::Step { class: error })?;
        Ok(answer)
    }

    async fn complete(
        &self,
        _context: &CallContext<'_, Metadata, Client>,
        call: &CompletionStepCall<'_>,
    ) -> Result<QueryAnswer, RagQueryError> {
        let request = completion_request(call);
        if let Some(router) = call.router {
            return router_answer(router, request).await;
        }
        let outcome = self
            .completion
            .call(request, call.logging)
            .await
            .map_err(|error| RagQueryError::Step { class: error.class })?;
        match outcome {
            CallOutcome::Response(body) => Ok(QueryAnswer::Response(ModelAnswer::parse(&body)?)),
            CallOutcome::ChatStream(stream) => Ok(QueryAnswer::ChatStream(stream)),
            CallOutcome::ResponsesStream(body) => Ok(QueryAnswer::ResponsesStream(body)),
        }
    }

    fn add_extra_cost(&self, logging: Option<&LoggingHandle>, cost: Decimal) {
        let Some(handle) = logging else {
            return;
        };
        let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .model_call_details
            .insert(String::from(ADDITIONAL_COST_KEY), decimal_json(cost));
    }
}

fn completion_request(call: &CompletionStepCall<'_>) -> RequestMap {
    let mut request = call.extras.clone();
    request.insert(String::from(MODEL_KEY), Json::Text(call.model.to_owned()));
    request.insert(
        String::from(MESSAGES_KEY),
        Json::List(call.messages.to_vec()),
    );
    request.insert(String::from(STREAM_KEY), Json::Bool(call.stream));
    request
}

async fn router_answer(
    router: &dyn RouterAnswers,
    request: RequestMap,
) -> Result<QueryAnswer, RagQueryError> {
    let answer = router
        .answer(request)
        .await
        .map_err(|error| RagQueryError::Step { class: error.class })?;
    match answer {
        AsyncAnswer::Response(body) => Ok(QueryAnswer::Response(ModelAnswer::parse(&body)?)),
        AsyncAnswer::Stream(stream) => Ok(QueryAnswer::RouterStream(stream)),
    }
}

pub mod pricing;
mod tests;
