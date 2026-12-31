use std::sync::Arc;

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_error::error::ErrorClass;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailMessage;
use betterlite_prompts::message_content::Message;
use betterlite_router::auto_router_compression::routing::{
    Initialized, ReadThrough, messages_for_routing,
};
use betterlite_router::auto_router_compression::{Markers, policy_for_model};
use betterlite_router::automatic_router_pipeline::HookCall;
// ast-grep-ignore: no-long-names - B8231 exports the lookup under this name.
use betterlite_server_base::registry_read_through::lookup::get_guardrail_with_read_through as read_guardrail;
use betterlite_server_guardrails::guardrail_dispatch::live::LiveGuardrail;
use betterlite_server_guardrails::guardrail_ports::read_through::RuntimeGuardrailLookup;

use super::{Attempt, internal};
use crate::app::guardrails::routes::GuardrailRouteState;
use crate::state::ServerState;

struct Guards<'server>(&'server ServerState);

impl ReadThrough for Guards<'_> {
    type Guard = LiveGuardrail;

    async fn initialized(&self, name: &str) -> Option<Initialized<Self::Guard>> {
        let routes = GuardrailRouteState::new(self.0);
        let source = RuntimeGuardrailLookup {
            runtime: Arc::clone(&routes.runtime),
        };
        let callback = read_guardrail(&source, &routes.read_through, name).await?;
        let guard = self.0.shared.guardrails.classes.by_name(name).await?;
        Some(Initialized { callback, guard })
    }
}

pub(super) async fn routing(
    attempt: &Attempt<'_>,
    model: &str,
    call: &HookCall<'_>,
) -> Result<Option<Vec<Message>>, ErrorClass> {
    let service = attempt.service;
    let markers = Markers {
        catalog: &attempt.snapshot.catalog,
        aliases: service.router.model_group_aliases().into_iter().collect(),
        authority: call.request.authority,
    };
    let Some(policy) =
        policy_for_model(Some(&markers), model, &call.request.tags).map_err(internal)?
    else {
        return Ok(None);
    };
    if policy.routing.is_none() || (policy.is_same && service.model_hop_armed) {
        return Ok(None);
    }
    let messages: Vec<GuardrailMessage> =
        transcode(call.messages.unwrap_or_default()).map_err(internal)?;
    messages_for_routing(
        &Guards(service.state),
        Some(&policy),
        Some(&messages),
        Some(model),
    )
    .await
    .map_err(internal)?
    .as_ref()
    .map(transcode)
    .transpose()
    .map_err(internal)
}
