use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_router::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use betterlite_router_ports::completion_ports::routing::RoutingAdapter;
use rand::make_rng;
use rand::rngs::StdRng;
use tokio::time::Instant;

use crate::proxy_router::handle::RouterHandle;
use crate::routing::automatic_router_pipeline::ServerHook;
use crate::state::ServerState;

// B021's Router.async_pre_routing_hook for the proxy's RouterCompletion, built per call over the live strategy registration
pub(super) struct ProxyPreRouting {
    pub(super) state: Weak<ServerState>,
    pub(super) router: Arc<RouterHandle>,
    // the selection adapter the tier health probes ask, bound once the assembly built it
    pub(super) eligibility: Mutex<Weak<RoutingAdapter>>,
    // litellm_settings.request_timeout, the caller's deadline the placement probes stop at
    pub(super) timeout: Duration,
}

#[async_trait]
impl PreRoutingHook for ProxyPreRouting {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
        context: CallContext<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        let Some(live) = self.state.upgrade() else {
            return Err(unavailable("the proxy is not running"));
        };
        // before the registration starts no strategy is selected, so the call arms by its own group and keeps it
        if live.shared.strategies.get().is_none() {
            if let Some(handle) = arm {
                handle.arm(None, call.messages).await?;
            }
            return Ok(None);
        }
        let adapter = self
            .eligibility
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade();
        let (Some(proxy), Some(selection)) = (self.router.get(), adapter) else {
            return Err(unavailable("the proxy router is not running"));
        };
        let responses_call = call.input.is_some() && call.messages.is_none();
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or_else(|| unavailable("the request timeout has no deadline"))?;
        // LiteLLM's strategies draw from the random module, which the OS seeds
        let mut random = make_rng::<StdRng>();
        let hook = ServerHook {
            state: &live,
            router: &proxy,
            caller: context.caller,
            eligibility: selection.as_ref(),
            // the selection's call shape names the surface, and the routing compression arms no model hop of its own
            surface: if responses_call {
                Surface::Responses
            } else {
                Surface::Chat
            },
            compaction: context.compaction,
            model_hop_armed: false,
            deadline,
            on_decision: None,
        };
        hook.hook(call, arm, &mut random).await
    }
}

fn unavailable(message: &str) -> HookError {
    HookError::from(ErrorClass::InternalServer(Box::new(ErrorContext {
        message: message.to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    })))
}
