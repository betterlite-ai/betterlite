use std::sync::Arc;

use betterlite_router_ports::call_ports::cooled::{CooledFallbacks, GenericCooldowns, Handoff};
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter;
use chrono::Utc;

use crate::api::responses_routes::attempt::policy::Walks;
use crate::app::inference::router_calls::ports::CallPorts;
use crate::app::inference::router_completion::RouterSeam;
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;

// The generic walk cools a failed fallback target with the routing Runtime's cooldown service and the system clock; a Responses create keeps its own walk.
pub(in super::super) fn install_fallbacks(ports: &mut CallPorts, seam: &RouterSeam<'_>) {
    let source = Arc::clone(&ports.source);
    let config = Arc::clone(&ports.fallbacks);
    let owned = Walks(Arc::new(GenericFallbacksAdapter {
        source: Arc::clone(&source),
        config: Arc::clone(&config),
    }));
    ports.generic.fallbacks = Arc::new(CooledFallbacks {
        adapter: GenericFallbacksAdapter { source, config },
        cooldowns: seam.runtime.map(|runtime| GenericCooldowns {
            service: Arc::clone(&runtime.cooldowns),
            clock: Utc::now,
        }),
        handoff: Some(Handoff {
            call_type: CALL_TYPE,
            walks: Arc::new(owned),
        }),
    });
}
