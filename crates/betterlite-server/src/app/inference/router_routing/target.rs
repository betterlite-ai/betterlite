use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_single_calls::RouterSingleCalls;

use super::{RouterRouting, images};

pub(super) enum RouterTarget {
    Generic(Arc<RouterGeneric>),
    Generation {
        single: Arc<RouterSingleCalls>,
        caller: Arc<UserAPIKeyAuth>,
    },
    Edit {
        generic: Arc<RouterGeneric>,
        caller: Arc<UserAPIKeyAuth>,
    },
    Table {
        call_type: &'static str,
        call_types: Arc<RouterCallTypes>,
    },
}

impl RouterTarget {
    pub(super) fn caller(&self) -> Option<Arc<UserAPIKeyAuth>> {
        match self {
            Self::Generation { caller, .. } | Self::Edit { caller, .. } => Some(Arc::clone(caller)),
            Self::Generic(_) | Self::Table { .. } => None,
        }
    }
}

impl RouterRouting {
    pub(super) async fn dispatch(
        &self,
        request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError> {
        match &self.target {
            RouterTarget::Generic(generic) | RouterTarget::Edit { generic, .. } => {
                generic
                    .dispatch_generic_call_type(self.route_type, request, scope)
                    .await
            }
            RouterTarget::Generation { single, .. } => {
                images::generation(single, request, scope).await
            }
            RouterTarget::Table {
                call_type,
                call_types,
            } => {
                let call = GenericRequest {
                    call_type: (*call_type).to_owned(),
                    args: request,
                    logging: scope.logging.clone(),
                    caller: None,
                };
                Box::pin(call_types.call_with(call)).await
            }
        }
    }
}
