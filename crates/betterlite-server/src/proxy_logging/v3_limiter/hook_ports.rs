use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_tag_budgets::cache::TagBudgetCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::source::CatalogStore;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_tokenizer::count::Counter;
use tokio::time::Instant;

use crate::proxy_logging::v3_limiter::HookPorts;
use crate::proxy_router::handle::RouterHandle;

use self::estimation_ports::{OwnedResponsesInput, OwnedTranslation};
use self::router_ports::{
    HandleDeploymentHealth, HandleDeploymentSnapshot, HandleModelGroups, HandleProviderResolution,
};
use self::tags::{FALLBACK_DEADLINE, HookTagResolver, StoreTagRows};

pub(super) mod estimation_ports;
pub(crate) mod router_ports;
mod tags;
mod tests;

pub struct HookPortInputs {
    pub router: Arc<RouterHandle>,
    pub store: Option<Arc<PostgresStore>>,
    pub tag_cache: Arc<dyn TagBudgetCache>,
    pub agents: Arc<AgentRegistry>,
    pub tokenizer: Arc<Counter>,
    pub catalog: Arc<ModelCatalog>,
    pub model_cost: Arc<CatalogStore>,
    pub failure_counters: Arc<RouterCounters<RoutingStateStore>>,
    pub responses_cache: Arc<ToolCallStore>,
    pub master_key: bool,
    pub deadline_seconds: f64,
}

#[must_use]
pub fn hook_ports(inputs: HookPortInputs) -> HookPorts {
    let deadline = Duration::try_from_secs_f64(inputs.deadline_seconds)
        .ok()
        .filter(|deadline| Instant::now().checked_add(*deadline).is_some())
        .unwrap_or(FALLBACK_DEADLINE);
    let translation = OwnedTranslation::new(
        Arc::clone(&inputs.router),
        inputs.model_cost,
        &inputs.catalog,
    );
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
                deadline_seconds: deadline.as_secs_f64(),
            }),
            deadline,
        }),
        translation: Arc::new(translation),
        responses: Arc::new(OwnedResponsesInput {
            cache: inputs.responses_cache,
            master_key: inputs.master_key,
            limits: ApiLimits::default(),
        }),
        input_tokens: inputs.tokenizer,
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
