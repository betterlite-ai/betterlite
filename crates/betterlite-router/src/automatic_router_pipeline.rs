use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;

use crate::affinity_claims::identity::SESSION_TTL_MARKER_KEY;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::pre_routing_registry::attempt::{record, stamp};
use crate::pre_routing_registry::bindings::Bindings;
use crate::pre_routing_registry::{Choice, Request, Snapshot};
use crate::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use crate::router_predicates::JsonMap;
use crate::semantic_router::service::RouteEmbedder;
use crate::tag_routing::request::CONSUMED_REQUEST_TAGS_KEY;

pub mod complexity;
pub mod error;
pub mod seams;
mod session_pins;
mod strategies;
mod tests;

use self::error::HookError;
use self::seams::{CompactionArm, HookPorts};

// the marker params this attempt forwarded, which _update_kwargs_with_deployment drops where the deployment sets its own
pub const FORWARDED_PARAMS_KEY: &str = "_alias_marker_forwarded_params";

// an attempt no strategy captures clears what an earlier attempt's router stamped, so a fallback never inherits it
const UNROUTED_KEYS: [&str; 4] = [
    "_autorouter_baseline_route",
    "routing_decision",
    SESSION_TTL_MARKER_KEY,
    CONSUMED_REQUEST_TAGS_KEY,
];

pub struct HookCall<'call> {
    pub model: &'call str,
    pub request_kwargs: &'call mut JsonMap,
    pub messages: Option<&'call [Message]>,
    pub input: Option<&'call Json>,
    pub specific_deployment: bool,
    pub request: &'call Request<'call>,
}

pub struct PreRouting<'deps, E>
where
    E: RouteEmbedder + 'static,
{
    pub snapshot: &'deps Snapshot<E>,
    pub bindings: &'deps Bindings<'deps>,
    pub ports: &'deps dyn HookPorts<E>,
    // litellm.turn_off_message_logging, which redacts the recorded decision's prompt text
    pub global_redaction: bool,
    pub on_decision: Option<&'deps (dyn Fn() + Sync)>,
}

impl<E> PreRouting<'_, E>
where
    E: RouteEmbedder + 'static,
{
    // Router.async_pre_routing_hook: one strategy routes on the routing messages and the call keeps its own
    pub async fn hook(
        &self,
        mut call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        let request = call.request;
        let name = self
            .snapshot
            .resolve(call.model, call.request_kwargs, self.bindings, request)
            .await?;
        self.ports.run_plugins(&name, &mut call).await?;
        let Some(choice) = self.snapshot.select(&name, request)? else {
            return unrouted(call, arm).await;
        };
        if let Some(handle) = arm {
            handle.arm(Some(&name), call.messages).await?;
        }
        self.ports
            .authorize(choice.marker.as_ref(), call.request_kwargs)
            .await?;
        let response = self.routed(&name, &choice, &mut call).await?;
        let forwarded = record(
            call.request_kwargs,
            Some(&choice),
            response.as_ref(),
            self.global_redaction,
        );
        if let Some(notify) = self.on_decision
            && response
                .as_ref()
                .is_some_and(|route| route.routing_decision.is_some())
        {
            notify();
        }
        if !forwarded.0.is_empty() {
            let keys = forwarded.0.into_iter().map(Json::Text).collect();
            let field = FORWARDED_PARAMS_KEY.to_owned();
            call.request_kwargs.insert(field, Json::List(keys));
        }
        Ok(response)
    }

    async fn routed(
        &self,
        name: &str,
        choice: &Choice<'_, E>,
        call: &mut HookCall<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        let compressed = self.ports.routing_messages(name, call).await?;
        let routing = HookCall {
            model: name,
            request_kwargs: &mut *call.request_kwargs,
            messages: compressed.as_deref().or(call.messages),
            input: call.input,
            specific_deployment: call.specific_deployment,
            request: call.request,
        };
        let mut routed = strategies::route(self.ports, choice, routing).await?;
        // routing-only compression never reaches the model call, which reads the answer's messages
        if let (Some(found), Some(rows)) = (routed.as_mut(), compressed)
            && found.messages.as_ref() == Some(&rows)
        {
            found.messages = call.messages.map(<[Message]>::to_vec);
        }
        Ok(routed)
    }
}

// the selection's seam over this service, so RouterCompletion's async pick runs it before the group resolves
#[async_trait]
impl<E> PreRoutingHook for PreRouting<'_, E>
where
    E: RouteEmbedder + 'static,
{
    // the ports one service is built over already hold the call's caller and compaction handle
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
        _context: CallContext<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        self.hook(call, arm).await
    }
}

// with no strategy the call still arms, with no compaction config, and records no decision
pub async fn unrouted(
    call: HookCall<'_>,
    arm: Option<&dyn CompactionArm>,
) -> Result<Option<PreRoutingResponse>, HookError> {
    if let Some(handle) = arm {
        handle.arm(None, call.messages).await?;
    }
    for key in UNROUTED_KEYS {
        stamp(call.request_kwargs, key, None);
    }
    Ok(None)
}
