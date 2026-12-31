mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::container_router_calls::types::ContainerCalls;
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_models::decisions::Json;
use betterlite_sdk::router_container::RouterContainer;
use betterlite_sdk::router_generic::RouterGeneric;

use super::UserRouterSource;
use crate::app::inference::containers::dispatch::ManagedId;

// the user Router's container methods: _init_containers_api_endpoints over its own generic call and SDK
#[async_trait]
impl UserRouterPorts<dyn ContainerCalls> for UserRouterSource {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn ContainerCalls>, UserConfigRefusal> {
        let user = self.build(user_config).await?;
        Ok(Arc::new(RouterContainer {
            generic: Arc::<RouterGeneric>::clone(&user.calls.generic),
            decoder: Arc::new(ManagedId),
            sdk: Arc::clone(&user.calls.containers),
        }))
    }
}
