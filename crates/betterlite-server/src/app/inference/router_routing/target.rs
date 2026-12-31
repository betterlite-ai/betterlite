use std::sync::Arc;

use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;

use super::RouterRouting;
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;

pub(super) enum RouterTarget {
    Generic(Arc<RouterGeneric>),
    Table {
        call_type: &'static str,
        call_types: Arc<RouterCallTypes>,
    },
    // the Responses create route's aresponses call, under the scope that route built with its caller
    Responses {
        call_types: Arc<RouterCallTypes>,
        scope: AttemptScope,
    },
}

impl RouterRouting {
    pub(super) async fn dispatch(
        &self,
        request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError> {
        let (call_type, call_types, attempt) = match &self.target {
            RouterTarget::Generic(generic) => {
                return generic
                    .dispatch_generic_call_type(self.route_type, request, scope)
                    .await;
            }
            RouterTarget::Table {
                call_type,
                call_types,
            } => (*call_type, call_types, scope),
            RouterTarget::Responses {
                call_types,
                scope: route_scope,
            } => (CALL_TYPE, call_types, route_scope),
        };
        let call = GenericRequest {
            call_type: call_type.to_owned(),
            args: request,
            logging: attempt.logging.clone(),
            caller: attempt.caller.clone(),
        };
        Box::pin(call_types.call_with(call)).await
    }
}
