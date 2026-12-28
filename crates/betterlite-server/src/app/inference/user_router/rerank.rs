mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_sdk::router_completion::types::AttemptScope;

use super::{UserRouter, UserRouterSource};
use crate::api::rerank_routes::UserRerank;
use crate::app::inference::route_ports::router_rerank::{router_request, single_rerank};

#[async_trait]
impl UserRouterPorts<dyn UserRerank> for UserRouterSource {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn UserRerank>, UserConfigRefusal> {
        Ok(Arc::new(self.build_for_call(user_config).await?))
    }
}

#[async_trait]
impl UserRerank for UserRouter {
    async fn arerank(
        &self,
        args: AsyncRerankArgs,
        caller: &UserAPIKeyAuth,
    ) -> Result<RerankResponse, RerankException> {
        let (model, request) = router_request(args);
        let scope = AttemptScope {
            caller: Some(Arc::new(caller.clone())),
            logging: None,
        };
        single_rerank(&self.calls.single, &model, request, &scope).await
    }
}
