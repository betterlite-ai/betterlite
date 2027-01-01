use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::container_router_calls::plan::{ContainerIdDecoder, DecodedContainerId};
use betterlite_core::api::container_router_calls::types::{
    ContainerCallArgs, ContainerCalls, ContainerReply, ContainerRouteType,
};
use betterlite_core::api::response_id_codecs::container::decode_container_id;
use betterlite_core::dispatch::container_call::{error::ContainerEntryError, run};
use betterlite_core::operation::container_call::ContainerCallRequest;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::{DuplicateCallType, GenericExecutors};
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_container::sdk::ContainerSdk;
use betterlite_sdk::router_container::{
    DirectContainer, GenericDispatch, RouterContainer, container_executors,
};
use betterlite_sdk::router_generic::RouterGeneric;

use super::sdk::Upstream;
use crate::app::inference::user_router::{UserRouterSource, containers::ContainerSource};
use crate::state::ServerState;

pub(crate) struct ManagedId;

impl ContainerIdDecoder for ManagedId {
    fn decode(&self, container_id: &str) -> DecodedContainerId {
        let decoded = decode_container_id(container_id);
        DecodedContainerId {
            provider: decoded.custom_llm_provider.flatten(),
            model_id: decoded.model_id.flatten(),
            response_id: decoded
                .response_id
                .unwrap_or_else(|| container_id.to_owned()),
        }
    }
}

pub(super) struct Dispatch {
    router: Option<Arc<dyn ContainerCalls>>,
    direct: Arc<dyn ContainerCalls>,
    state: Arc<ServerState>,
}

impl Dispatch {
    pub(super) fn new(state: &Arc<ServerState>) -> Result<Self, DuplicateCallType> {
        let sdk: Arc<dyn ContainerSdk> = Arc::new(Upstream::new(state));
        let executors = GenericExecutors::new(container_executors(&sdk))?;
        let router = state
            .shared
            .router_calls
            .get()
            .map(|calls| -> Arc<dyn ContainerCalls> {
                let generic = Routed {
                    router: Arc::clone(&calls.generic),
                    executors,
                };
                Arc::new(RouterContainer {
                    generic: Arc::new(generic),
                    decoder: Arc::new(ManagedId),
                    sdk: Arc::clone(&sdk),
                })
            });
        Ok(Self {
            router,
            direct: Arc::new(DirectContainer { sdk }),
            state: Arc::clone(state),
        })
    }

    pub(super) async fn execute(
        &self,
        route: ContainerRouteType,
        args: ContainerCallArgs,
        key: &UserAPIKeyAuth,
    ) -> Result<ContainerReply, ContainerEntryError> {
        let request = ContainerCallRequest {
            route,
            args,
            user_model: self.state.shared.cli.user_model.clone(),
            router: self.router.as_ref().map(Arc::clone),
            direct: Arc::clone(&self.direct),
            users: Arc::new(ContainerSource {
                source: UserRouterSource {
                    state: Arc::clone(&self.state),
                },
                caller: Arc::new(key.clone()),
            }),
        };
        run(request).await
    }
}

// Use the gateway executor for the fallback walk so create retains the provider's hidden cost headers.
struct Routed {
    router: Arc<RouterGeneric>,
    executors: GenericExecutors,
}

#[async_trait]
impl GenericDispatch for Routed {
    async fn dispatch(
        &self,
        call_type: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let executor = self.executors.executor(call_type)?;
        let generic = GenericRequest {
            call_type: call_type.to_owned(),
            args: request,
            logging: None,
            caller: None,
        };
        self.router
            .generic_call_with_fallbacks(executor, None, generic)
            .await
    }
}
