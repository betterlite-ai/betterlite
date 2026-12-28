mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;

use super::{UserRouter, UserRouterSource};
use crate::api::rerank_routes::RerankRouter;
use crate::app::inference::route_ports::router_rerank::{router_request, single_rerank};

#[async_trait]
impl UserRouterPorts<dyn RerankRouter> for UserRouterSource {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn RerankRouter>, UserConfigRefusal> {
        Ok(Arc::new(self.build(user_config).await?))
    }
}

#[async_trait]
impl RerankRouter for UserRouter {
    async fn arerank(&self, args: AsyncRerankArgs) -> Result<RerankResponse, RerankException> {
        let (model, request) = router_request(args);
        single_rerank(&self.calls.single, &model, request).await
    }
}
