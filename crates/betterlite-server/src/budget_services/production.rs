use std::sync::Arc;
use std::time::Instant;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_key_budgets::key_budget::BUDGET_EXCEEDED_STATUS;
use betterlite_auth::model_budget_limiter::clock::SystemClock;
use betterlite_auth::model_budget_values::candidates::BedrockCatalog;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::spend_reseed::production::production_reseed;
use betterlite_auth::spend_reseed::sql::SqlSpendCounterRows;
use betterlite_auth::spend_writes::source::SourceSpendCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::source::CatalogStore;
use betterlite_router::routing_value_store::Clock;
use betterlite_server_management::key_info::spend::OwnedDurations;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use crate::routing::routing_value_store::wall_clock;

use super::error::BudgetServicesError;
use super::{BudgetServices, LimiterParts, SettlementParts};

mod tests;

const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;
const SPEND_CACHE_TTL_SECONDS: f64 = 60.0_f64;

pub struct ProductionBudget {
    pub db: Option<Arc<PostgresStore>>,
    pub auth_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub model_cost: Arc<CatalogStore>,
    pub tasks: TaskTracker,
    pub reservations_enabled: bool,
    pub spend_counter_cache: Arc<DualCache<LocalMemoryOps>>,
}

pub struct Budget {
    pub spend_counter_cache: Arc<DualCache<LocalMemoryOps>>,
    pub services: Arc<BudgetServices>,
}

// each budget check reads the bedrock prices of the map this store holds when it runs
pub struct CatalogBedrock {
    pub model_cost: Arc<CatalogStore>,
}

impl BedrockCatalog for CatalogBedrock {
    fn base_model(&self, model: &str) -> String {
        get_bedrock_base_model(model)
    }

    fn prices_as_bedrock(&self, base_model: &str) -> bool {
        self.model_cost
            .load()
            .catalog
            .metadata(base_model)
            .is_some_and(|metadata| metadata.provider.starts_with("bedrock"))
    }
}

// the spend_counter_cache starts without Redis and stays shared by the limiter, settlement and caller so B8377's coordination Redis attachment reaches all of them
pub fn build(inputs: ProductionBudget) -> Result<Budget, BudgetServicesError> {
    let ProductionBudget {
        db,
        auth_cache,
        model_cost,
        tasks,
        reservations_enabled,
        spend_counter_cache,
    } = inputs;
    let spend_clock = wall_clock();
    let zones = TimeZoneDatabase::from_env();
    let parts = LimiterParts {
        durations: Box::new(OwnedDurations {
            zones: zones.clone(),
        }),
        catalog: Box::new(CatalogBedrock { model_cost }),
        clock: Box::new(SystemClock {
            started: Instant::now(),
        }),
        spend_clock,
        budget_exceeded_status: BUDGET_EXCEEDED_STATUS,
        tasks: tasks.clone(),
    };
    let settlement = db.map(|store| settlement_parts(store.as_ref(), zones, auth_cache, tasks));
    let services = BudgetServices::new(
        Arc::clone(&spend_counter_cache),
        settlement,
        parts,
        reservations_enabled,
    )?;
    Ok(Budget {
        spend_counter_cache,
        services: Arc::new(services),
    })
}

pub fn counter_cache(
    spend_clock: Clock,
) -> Result<Arc<DualCache<LocalMemoryOps>>, BudgetServicesError> {
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, spend_clock)
        .map_err(BudgetServicesError::Cache)?;
    Ok(Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(SPEND_CACHE_TTL_SECONDS),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    )))
}

fn settlement_parts(
    store: &PostgresStore,
    zones: TimeZoneDatabase,
    auth_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    tasks: TaskTracker,
) -> SettlementParts<SqlSpendCounterRows> {
    let sources: Arc<dyn SourceSpendCache> = auth_cache;
    SettlementParts {
        batch: Arc::new(SpendCounterScope::default()),
        reseed: Arc::new(production_reseed(
            PostgresStore::clone(store),
            Arc::new(OwnedDurations { zones }),
            tasks,
        )),
        sources,
    }
}
