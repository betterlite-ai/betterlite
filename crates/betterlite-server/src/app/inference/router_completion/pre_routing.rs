use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::automatic_router_pipeline::{HookCall, unrouted};
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_router::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use betterlite_router_ports::completion_ports::routing::RoutingAdapter;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use opentelemetry::Context;
use rand::make_rng;
use rand::rngs::StdRng;
use tokio::time::Instant;

use crate::proxy_router::handle::RouterHandle;
use crate::routing::automatic_router_pipeline::ServerHook;
use crate::state::ServerState;

// Scope counts to a single selection so a duplicate decision cannot hide a missing retry decision.
type Observe = dyn Fn(&str, usize) + Send + Sync;
pub(super) struct DecisionObserver(pub(super) Arc<Observe>);

// B021's Router.async_pre_routing_hook for the proxy's RouterCompletion, built per call over the live strategy registration
pub(super) struct ProxyPreRouting {
    pub(super) state: Weak<ServerState>,
    pub(super) router: Arc<RouterHandle>,
    // the selection adapter the tier health probes ask, bound once the assembly built it
    pub(super) eligibility: Mutex<Weak<RoutingAdapter>>,
    // litellm_settings.request_timeout, the caller's deadline the placement probes stop at
    pub(super) timeout: Duration,
}

impl ProxyPreRouting {
    fn services(&self) -> Result<(Arc<ProxyRouter>, Arc<RoutingAdapter>), HookError> {
        let adapter = self
            .eligibility
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade();
        self.router
            .get()
            .zip(adapter)
            .ok_or_else(|| unavailable("the proxy router is not running"))
    }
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
        // Before registration, arm by the requested group and clear stale routing metadata.
        if live.shared.strategies.get().is_none() {
            return unrouted(call, arm).await;
        }
        let (proxy, selection) = self.services()?;

        let model = call.model;
        let decisions = AtomicUsize::new(0);
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or_else(|| unavailable("the request timeout has no deadline"))?;
        // LiteLLM's strategies draw from the random module, which the OS seeds
        let mut random = make_rng::<StdRng>();
        let result = ServerHook {
            state: &live,
            router: &proxy,
            caller: context.caller,
            eligibility: selection.as_ref(),
            // the selection's call shape names the surface, and the routing compression arms no model hop of its own
            surface: surface_for(&call),
            compaction: context.compaction,
            model_hop_armed: false,
            deadline,
            on_decision: Some(&|| {
                decisions.fetch_add(1, Ordering::Relaxed);
            }),
        }
        .hook(call, arm, &mut random)
        .await;
        if let Some(observer) = Context::current().get::<DecisionObserver>() {
            (observer.0)(model, decisions.load(Ordering::Relaxed));
        }
        result
    }
}

// The semantic classifier can resolve input from kwargs even when no explicit input names a Responses ceiling.
pub(super) fn surface_for(call: &HookCall<'_>) -> Surface {
    let input = call.input.or_else(|| call.request_kwargs.get("input"));
    if call.messages.is_none() && input.is_some_and(|value| !matches!(value, Json::Null)) {
        Surface::Responses
    } else {
        Surface::Chat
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
