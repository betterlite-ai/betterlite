use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_error::error::ErrorClass;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_sdk::rag_query_call::pipeline::RerankStepCall;
use betterlite_sdk::rag_query_call::pipeline::native::pricing::RagPricing;
use betterlite_sdk::rag_query_call::pipeline::native::{VectorStoreCost, VectorStoreRerank};
use indexmap::IndexMap;

use crate::api::rerank_routes::RerankRouter as _;
use crate::api::rerank_routes::direct::DirectRerank;
use crate::cost_service::CostService;
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;

// the price map litellm.model_cost holds on the proxy: the router's, with its deployments' prices, or the public one
enum PriceMap {
    Router(Arc<ProxyRouter>),
    Public(Arc<CostService<ProviderFormulas>>),
}

impl PriceMap {
    fn held(server: &ServerState) -> Option<Self> {
        if let Some(router) = server.shared.router.get() {
            return Some(Self::Router(router));
        }
        let service = server.cost_service.service.as_ref().ok()?;
        Some(Self::Public(Arc::clone(service)))
    }

    fn lookup(&self) -> &CatalogLookup {
        match self {
            Self::Router(router) => &router.lookup,
            Self::Public(service) => &service.lookup,
        }
    }
}

// aquery's vector_store_search_cost over the proxy's price map
pub(super) struct ProxyPricing {
    pub(super) server: Arc<ServerState>,
}

impl VectorStoreCost for ProxyPricing {
    fn search_cost(
        &self,
        provider: &str,
        model: Option<&str>,
        response: &VectorStoreSearchResponse,
    ) -> Option<GenericCostResult> {
        let held = PriceMap::held(&self.server)?;
        let pricing = RagPricing {
            lookup: held.lookup(),
        };
        pricing.search_cost(provider, model, response)
    }
}

// aquery's litellm.arerank: the direct rerank call, its rerank_cost left in _hidden_params
pub(super) struct RagRerank {
    pub(super) direct: DirectRerank,
    pub(super) server: Arc<ServerState>,
}

#[async_trait]
impl VectorStoreRerank for RagRerank {
    async fn rerank(&self, call: &RerankStepCall<'_>) -> Result<RerankResponse, ErrorClass> {
        let args = AsyncRerankArgs {
            model: call.model.to_owned(),
            query: call.query.to_owned(),
            documents: call.documents.clone(),
            custom_llm_provider: None,
            top_n: call.top_n,
            rank_fields: None,
            return_documents: None,
            max_chunks_per_doc: None,
            kwargs: IndexMap::new(),
        };
        let mut response = self
            .direct
            .arerank(args)
            .await
            .map_err(|raised| raised.class)?;
        if let Some(held) = PriceMap::held(&self.server) {
            let pricing = RagPricing {
                lookup: held.lookup(),
            };
            if let Some(resolved) = pricing.resolved(call.model) {
                let provider = resolved.provider.slug();
                pricing.price_rerank(&mut response, call.model, provider);
            }
        }
        Ok(response)
    }
}
