use std::fmt::{self, Debug};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_request_models::catalog::{ManagedIdDecoders, ModelCatalog};
use betterlite_auth::reservation_cost::error::{ModelInfoError, ReservationCostError};
use betterlite_auth::reservation_cost::input_cost::estimate_request_input_cost;
use betterlite_auth::reservation_cost::{
    EstimateRequest, EstimateSources, ModelInfoSource, ReservationTokens, RouterModelInfo,
    count_request_input_tokens, estimate_request_max_cost,
};
use betterlite_auth::reservation_request::ports::ReservationCostSource;
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_models::model_registration::JsonObject;
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::reservation::schedule::BoundedPool;
use betterlite_tokenizer::reservation::{
    ParsedRequest, count_input_tokens, count_input_tokens_for_model,
};
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::router_views::view::RouterView;

// B1695's counts over the routes' one tokenizer; without it nothing is counted, the answer a failed count gives
pub(crate) struct TokenCounts<'request> {
    pub(crate) counter: Option<&'request Arc<Counter>>,
    pub(crate) pool: &'request BoundedPool,
}

impl Debug for TokenCounts<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenCounts")
            .field("counts_tokens", &self.counter.is_some())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ReservationTokens for TokenCounts<'_> {
    async fn count_input_tokens(
        &self,
        body: &JsonObject,
        models: &[String],
    ) -> IndexMap<String, usize> {
        let Some(counter) = self.counter else {
            return IndexMap::new();
        };
        // the pinned TOKEN_COUNTER route rollout is Python only, so the raw bytes never reach the count
        let request = ParsedRequest {
            body,
            raw_body: None,
        };
        count_input_tokens(counter, request, models, self.pool).await
    }

    async fn count_input_tokens_for_model(&self, body: &JsonObject, model: &str) -> Option<usize> {
        let counter = self.counter?;
        count_input_tokens_for_model(counter, body, model).await
    }
}

// B3001's estimate over the router view this request read, or the public price lookup while no router is installed
pub(crate) struct RequestEstimates<'request> {
    pub(crate) router: Option<RouterView>,
    pub(crate) tokens: TokenCounts<'request>,
    pub(crate) lookup: Option<&'request CatalogLookup>,
    pub(crate) catalog: Option<&'request dyn ModelCatalog>,
    pub(crate) decoders: &'request dyn ManagedIdDecoders,
}

impl RequestEstimates<'_> {
    // one source set per call, so the counts a request computed are the ones its costs read
    fn sources(&self) -> EstimateSources<'_> {
        EstimateSources {
            router: self
                .router
                .as_ref()
                .map(|view| -> &dyn RouterModelInfo { view }),
            model_info: self,
            tokens: &self.tokens,
            catalog: self.catalog,
            decoders: self.decoders,
        }
    }
}

impl Debug for RequestEstimates<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestEstimates")
            .field("router", &self.router)
            .field("tokens", &self.tokens)
            .field("has_lookup", &self.lookup.is_some())
            .finish_non_exhaustive()
    }
}

impl ModelInfoSource for RequestEstimates<'_> {
    fn get_model_info(&self, model: &str) -> Result<Option<JsonObject>, ModelInfoError> {
        model_info(self.router.as_ref(), self.lookup, model)
    }
}

// litellm.get_model_info: the installed router's cost map with the deployments it registered, else the public lookup
pub(crate) fn model_info(
    router: Option<&RouterView>,
    lookup: Option<&CatalogLookup>,
    model: &str,
) -> Result<Option<JsonObject>, ModelInfoError> {
    if let Some(view) = router {
        return Ok(view.router.model_info(model, None));
    }
    let Some(record) = lookup.and_then(|lookup| lookup.resolved(model, None)) else {
        return Ok(None);
    };
    // the raw record keeps array fields such as tiered_pricing, which the scalar price record drops
    serde_json::from_str::<JsonObject>(record.get())
        .map(Some)
        .map_err(|error| {
            tracing::debug!(%error, model, "the public price record is not a model info object");
            ModelInfoError::Unavailable
        })
}

#[async_trait]
impl ReservationCostSource for RequestEstimates<'_> {
    async fn input_tokens(
        &self,
        request: &EstimateRequest<'_>,
    ) -> Result<IndexMap<String, usize>, ReservationCostError> {
        count_request_input_tokens(request, &self.sources()).await
    }

    async fn max_cost(
        &self,
        request: &EstimateRequest<'_>,
        input_token_counts: Option<&IndexMap<String, usize>>,
    ) -> Result<Option<Decimal>, ReservationCostError> {
        estimate_request_max_cost(request, &self.sources(), input_token_counts).await
    }

    async fn input_cost(
        &self,
        request: &EstimateRequest<'_>,
        input_token_counts: Option<&IndexMap<String, usize>>,
    ) -> Result<Option<Decimal>, ReservationCostError> {
        estimate_request_input_cost(request, &self.sources(), input_token_counts).await
    }
}
