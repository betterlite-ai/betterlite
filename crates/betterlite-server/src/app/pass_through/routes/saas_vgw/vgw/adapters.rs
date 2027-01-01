use std::sync::Arc;

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_router::model_catalog_lookup::error::LookupError;

use crate::api::proxy_endpoint_support::ModelNameCatalog;
use crate::app::pass_through::llm_pipeline::LlmProcessor;
use crate::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use crate::passthrough_route_helpers::router_relay::RouterPassthrough;
use crate::router_views::RouterViews;

// llm_router.get_model_names() asked per request, so a router the database sync installs later is the one asked
pub struct LiveModelNames {
    pub views: Arc<RouterViews>,
}

impl ModelNameCatalog for LiveModelNames {
    fn model_names(&self) -> Result<Vec<String>, LookupError> {
        let Some(view) = self.views.current() else {
            return Ok(Vec::new());
        };
        let snapshot = view.router.catalog_snapshot();
        let indexes = view.router.indexes_snapshot();
        let queries = view.router.catalog_queries(&snapshot, &indexes);
        ModelNameCatalog::model_names(&queries.lookup)
    }
}

// the route raises what _handle_llm_api_exception answered, and openai_exception_handler renders it
pub struct RenderedProcessor {
    pub processor: Arc<LlmProcessor>,
    pub include_call_id: bool,
}

#[async_trait]
impl PassthroughProcessor<UserAPIKeyAuth, Arc<dyn RouterPassthrough>> for RenderedProcessor {
    type Error = Response;

    async fn process_passthrough(
        &self,
        call: PassthroughCall<UserAPIKeyAuth, Arc<dyn RouterPassthrough>>,
    ) -> Result<Response, Response> {
        self.processor
            .process_passthrough(call)
            .await
            .map_err(|answer| answer.response(self.include_call_id))
    }
}
