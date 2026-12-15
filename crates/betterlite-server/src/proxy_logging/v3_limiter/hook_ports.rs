use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_tag_budgets::cache::TagBudgetCache;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_tokenizer::count::Counter;

use crate::proxy_logging::v3_limiter::HookPorts;
use crate::proxy_router::handle::RouterHandle;

use self::estimation_ports::{OwnedInputTokenCounter, OwnedResponsesInput, OwnedTranslation};
use self::router_ports::{
    HandleDeploymentHealth, HandleDeploymentSnapshot, HandleModelGroups, HandleProviderResolution,
};
use self::tags::{HookTagResolver, StoreTagRows};

mod estimation_ports;
mod router_ports;
mod tags;
mod tests;

pub struct HookPortInputs {
    pub router: Arc<RouterHandle>,
    pub store: Option<Arc<PostgresStore>>,
    pub tag_cache: Arc<dyn TagBudgetCache>,
    pub agents: Arc<AgentRegistry>,
    pub tokenizer: Arc<Counter>,
    pub failure_counters: Arc<RouterCounters<RoutingStateStore>>,
}

#[must_use]
pub fn hook_ports(inputs: HookPortInputs) -> HookPorts {
    HookPorts {
        agents: inputs.agents,
        health: Arc::new(HandleDeploymentHealth {
            router: Arc::clone(&inputs.router),
            counters: inputs.failure_counters,
        }),
        tags: Arc::new(HookTagResolver {
            database: inputs.store.is_some(),
            tag_cache: inputs.tag_cache,
            rows: Arc::new(StoreTagRows {
                store: inputs.store,
            }),
        }),
        translation: Arc::new(OwnedTranslation::new(Arc::clone(&inputs.router))),
        responses: Arc::new(OwnedResponsesInput::new()),
        input_tokens: Arc::new(OwnedInputTokenCounter {
            counter: inputs.tokenizer,
        }),
        native: Arc::new(HandleProviderResolution {
            router: Arc::clone(&inputs.router),
        }),
        router: Some(Arc::new(HandleDeploymentSnapshot {
            router: Arc::clone(&inputs.router),
        })),
        model_groups: Arc::new(HandleModelGroups {
            router: inputs.router,
        }),
    }
}
