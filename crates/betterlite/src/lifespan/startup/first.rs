#![allow(
    clippy::disallowed_types,
    reason = "start makes the store and reader slots empty, and the database open fills each once"
)]

use std::sync::{Arc, OnceLock};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server::budget_services::production::counter_cache;
use betterlite_server::routing::routing_value_store::wall_clock;
use betterlite_server::spend::runtime::SpendRuntimeSlot;
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_ops::coord_redis_boot::attach::CLI_SSO_SESSION_TTL_SECONDS;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::guardrail_classes::mcp_ports::McpSlot;
use crate::proxy_state::ProxyState;

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

// the values load_config and the database open read before either runs
pub(super) struct First {
    pub(super) tasks: TaskTracker,
    pub(super) health_cancel: CancellationToken,
    pub(super) store_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    pub(super) reader_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    pub(super) availability: Arc<Availability>,
    // the MCP guardrail ports, filled once the registry and the database exist
    pub(super) mcp_reads: McpSlot,
    pub(super) failure_alerts: Arc<DbFailureAlerts>,
    pub(super) proxy_state: Arc<ProxyState>,
    pub(super) spend_counter_cache: Arc<DualCache<LocalMemoryOps>>,
    pub(super) cli_sso_cache: Arc<DualCache<LocalMemoryOps>>,
    pub(super) clock: Clock,
    // the slot the startup steps handed over, which the spend install fills once and Started carries to stop
    pub(super) spend_runtime: SpendRuntimeSlot,
}

pub(super) fn made_first(spend_runtime: SpendRuntimeSlot) -> Result<First, LifespanError> {
    let clock = wall_clock();
    let spend_counter_cache = counter_cache(Arc::clone(&clock))
        .map_err(|error| StepError::new("spend_counter_cache", error))?;
    let cli_sso_memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, Arc::clone(&clock))
        .map_err(|error| StepError::new("cli_sso_cache", error))?;
    let cli_sso_cache = DualCache::new(
        Arc::new(cli_sso_memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(CLI_SSO_SESSION_TTL_SECONDS),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    );
    Ok(First {
        tasks: TaskTracker::new(),
        health_cancel: CancellationToken::new(),
        store_slot: Arc::new(OnceLock::new()),
        reader_slot: Arc::new(OnceLock::new()),
        availability: Arc::new(Availability::default()),
        mcp_reads: McpSlot::default(),
        failure_alerts: Arc::new(DbFailureAlerts::default()),
        proxy_state: Arc::new(ProxyState::default()),
        spend_counter_cache,
        cli_sso_cache: Arc::new(cli_sso_cache),
        clock,
        spend_runtime,
    })
}
