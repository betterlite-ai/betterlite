use std::sync::Arc;

use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;

use super::audio::Audio;
use super::failure::generic_failure;
use super::{RouterRouting, routed};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;

pub(super) enum RouterTarget {
    Audio(Audio),
    Generic(Arc<RouterGeneric>),
    Table {
        call_type: &'static str,
        call_types: Arc<RouterCallTypes>,
    },
}

impl RouterRouting {
    pub(super) async fn dispatch(
        &self,
        request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let outcome = match &self.target {
            RouterTarget::Audio(audio) => return audio.call(self.route_type, request, scope).await,
            RouterTarget::Generic(generic) => {
                generic
                    .dispatch_generic_call_type(self.route_type, request, scope)
                    .await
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
        };
        routed(outcome.map_err(generic_failure)?)
    }
}
