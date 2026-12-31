mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::container_router_calls::types::ContainerCalls;
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_container::{GenericDispatch, RouterContainer};
use betterlite_sdk::router_generic::RouterGeneric;

use super::UserRouterSource;
use crate::app::inference::containers::dispatch::ManagedId;

pub(crate) struct ContainerSource {
    pub(crate) source: UserRouterSource,
    pub(crate) caller: Arc<UserAPIKeyAuth>,
}

#[async_trait]
impl UserRouterPorts<dyn ContainerCalls> for ContainerSource {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn ContainerCalls>, UserConfigRefusal> {
        let user = self.source.build_for_call(user_config).await?;
        let dispatch = ScopedDispatch {
            generic: Arc::clone(&user.calls.generic),
            scope: AttemptScope {
                caller: Some(Arc::clone(&self.caller)),
                logging: None,
            },
        };
        Ok(Arc::new(RouterContainer {
            generic: Arc::new(dispatch),
            decoder: Arc::new(ManagedId),
            sdk: Arc::clone(&user.calls.containers),
        }))
    }
}

struct ScopedDispatch {
    generic: Arc<RouterGeneric>,
    scope: AttemptScope,
}

#[async_trait]
impl GenericDispatch for ScopedDispatch {
    async fn dispatch(
        &self,
        call_type: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        self.generic
            .dispatch_generic_call_type(call_type, request, &self.scope)
            .await
    }
}
