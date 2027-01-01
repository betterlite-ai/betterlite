mod cache;
pub mod error;
mod model_budget;
pub mod production;
mod reservation;
pub mod reservation_ports;
mod shared_spend;
pub(crate) mod tests;

use std::sync::Arc;

use betterlite_auth::auth_key_validation::ports::EndUserModelBudgetLimiter;
use betterlite_auth::auth_model_budgets::limits::{
    KeyModelBudgetLimiter, TeamModelBudgetLimiter, UserModelBudgetLimiter,
};
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_limiter::ModelBudgetLimiter;
use betterlite_auth::model_budget_limiter::clock::BudgetClock;
use betterlite_auth::model_budget_values::candidates::BedrockCatalog;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::spend_reseed::reseed::SpendCounterReseed;
use betterlite_auth::spend_reseed::rows::SpendCounterRows;
use betterlite_auth::spend_writes::SpendCounterWrites;
use betterlite_auth::spend_writes::batch::CounterBatch;
use betterlite_auth::spend_writes::error::SpendWriteError;
use betterlite_auth::spend_writes::source::SourceSpendCache;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::spend_rows::rows::SpendCounterRows as DbSpendCounterRows;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::startup::register_first;
use betterlite_router::routing_value_store::Clock;
use betterlite_server_base::middleware::budget_release::ReservationReleaser;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use self::cache::BudgetCache;
use self::error::BudgetServicesError;
use self::model_budget::ModelBudgetPorts;
use self::model_budget::callback::CALLBACK_NAME;
use self::reservation::{NoSettlement, SpendCounterEngine};
use self::reservation_ports::ReservationBackend;
use self::reservation_ports::validation::ValidationCounters;
use self::shared_spend::SpendCounterCache;
use crate::shadow_eval_job_loading::attempt::SpendCounter;
use crate::shadow_evaluation::pipeline::JobSpendReader;
use crate::spend::settlement::ports::ReservationSettlement;

pub type BudgetReleaser =
    dyn ReservationReleaser<Reservation = ReservationHandle, Error = SettlementError>;

pub struct LimiterParts {
    pub durations: Box<dyn DurationParser + Send + Sync>,
    pub catalog: Box<dyn BedrockCatalog + Send + Sync>,
    pub clock: Box<dyn BudgetClock>,
    pub spend_clock: Clock,
    pub budget_exceeded_status: u16,
    pub tasks: TaskTracker,
}

pub struct SettlementParts<Rows: SpendCounterRows> {
    pub batch: Arc<dyn CounterBatch>,
    pub reseed: Arc<SpendCounterReseed<Rows>>,
    pub sources: Arc<dyn SourceSpendCache>,
}

// the shadow job spend pair over the same counters, absent when no settlement backend was supplied
#[derive(Clone)]
pub struct SpendCounters {
    pub reader: Arc<dyn JobSpendReader>,
    pub writer: Arc<dyn SpendCounter<Error = SpendWriteError>>,
}

struct SettlementPorts {
    settlement: Arc<dyn ReservationSettlement>,
    releaser: Arc<BudgetReleaser>,
    spend: Option<SpendCounters>,
    validation: Option<Arc<dyn ValidationCounters>>,
    reservations: Option<Arc<dyn ReservationBackend>>,
}

// _PROXY_VirtualKeyModelMaxBudgetLimiter plus B3003's settlement, all built once over the one spend_counter_cache
pub struct BudgetServices {
    key_limiter: Arc<dyn KeyModelBudgetLimiter>,
    user_limiter: Arc<dyn UserModelBudgetLimiter>,
    team_limiter: Arc<dyn TeamModelBudgetLimiter>,
    end_user_limiter: Arc<dyn EndUserModelBudgetLimiter>,
    callback: Arc<dyn CallbackLogger>,
    settled: SettlementPorts,
    identity: CallbackIdentity,
}

impl BudgetServices {
    pub fn new<Memory, Rows>(
        spend_counter_cache: Arc<DualCache<Memory>>,
        settlement: Option<SettlementParts<Rows>>,
        parts: LimiterParts,
        reservations_enabled: bool,
    ) -> Result<Self, BudgetServicesError>
    where
        Memory: MemoryCacheOps + 'static,
        Rows: SpendCounterRows + DbSpendCounterRows + 'static,
    {
        // a broken spend cache must stop the boot, not fail the first limiter read
        let _probe = spend_counter_cache
            .in_memory_cache
            .get_cache("")
            .map_err(BudgetServicesError::Cache)?;
        let limiter = Arc::new(ModelBudgetLimiter {
            cache: BudgetCache::new(
                Arc::clone(&spend_counter_cache),
                parts.spend_clock,
                parts.tasks,
            ),
            durations: parts.durations,
            catalog: parts.catalog,
            clock: parts.clock,
            budget_exceeded_status: parts.budget_exceeded_status,
        });
        let shared = Arc::new(ModelBudgetPorts { limiter });
        let key_limiter: Arc<dyn KeyModelBudgetLimiter> =
            Arc::<ModelBudgetPorts<BudgetCache<Memory>>>::clone(&shared);
        let user_limiter: Arc<dyn UserModelBudgetLimiter> =
            Arc::<ModelBudgetPorts<BudgetCache<Memory>>>::clone(&shared);
        let team_limiter: Arc<dyn TeamModelBudgetLimiter> =
            Arc::<ModelBudgetPorts<BudgetCache<Memory>>>::clone(&shared);
        let end_user_limiter: Arc<dyn EndUserModelBudgetLimiter> =
            Arc::<ModelBudgetPorts<BudgetCache<Memory>>>::clone(&shared);
        let callback: Arc<dyn CallbackLogger> = shared;
        let settled = settlement_ports(spend_counter_cache, settlement, reservations_enabled);
        Ok(Self {
            key_limiter,
            user_limiter,
            team_limiter,
            end_user_limiter,
            callback,
            settled,
            identity: CallbackIdentity {
                class_name: CALLBACK_NAME.to_owned(),
                attributes: IndexMap::new(),
            },
        })
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8660 hands auth each port by name
    pub fn key_limiter(&self) -> Arc<dyn KeyModelBudgetLimiter> {
        Arc::clone(&self.key_limiter)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8660 hands auth each port by name
    pub fn user_limiter(&self) -> Arc<dyn UserModelBudgetLimiter> {
        Arc::clone(&self.user_limiter)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8660 hands auth each port by name
    pub fn team_limiter(&self) -> Arc<dyn TeamModelBudgetLimiter> {
        Arc::clone(&self.team_limiter)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8660 hands auth each port by name
    pub fn end_user_limiter(&self) -> Arc<dyn EndUserModelBudgetLimiter> {
        Arc::clone(&self.end_user_limiter)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8660 hands auth the one success hook
    pub fn callback(&self) -> Arc<dyn CallbackLogger> {
        Arc::clone(&self.callback)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8610 keeps the settlement port beside the services
    pub fn settlement(&self) -> Arc<dyn ReservationSettlement> {
        Arc::clone(&self.settled.settlement)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8680 installs the release layer with this releaser
    pub fn releaser(&self) -> Arc<BudgetReleaser> {
        Arc::clone(&self.settled.releaser)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8610 keeps the shadow job counters beside the services
    pub fn spend_counters(&self) -> Option<SpendCounters> {
        self.settled.spend.clone()
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10538 hands the reservation slot the counter engine
    pub fn reservations(&self) -> Option<Arc<dyn ReservationBackend>> {
        self.settled.reservations.clone()
    }

    // LiteLLM adds the limiter at import, so it goes first even after start registered entries; a second call keeps the list
    #[must_use]
    pub fn register(&self, registry: &mut CallbackRegistry) -> Registration {
        register_first(
            registry,
            self.identity.clone(),
            CallbackSink::Logger(Arc::clone(&self.callback)),
            CallbackList::Callbacks,
        )
    }
}

fn settlement_ports<Memory, Rows>(
    spend_counter_cache: Arc<DualCache<Memory>>,
    settlement: Option<SettlementParts<Rows>>,
    reservations_enabled: bool,
) -> SettlementPorts
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    let Some(settlement_parts) = settlement else {
        if reservations_enabled {
            tracing::warn!(
                "budget reservation is on but no database is configured, so no request reserves budget"
            );
        }
        let no_settlement = Arc::new(NoSettlement);
        return SettlementPorts {
            settlement: Arc::<NoSettlement>::clone(&no_settlement),
            releaser: Arc::<NoSettlement>::clone(&no_settlement),
            spend: Some(SpendCounters {
                reader: Arc::new(SpendCounterCache {
                    cache: spend_counter_cache,
                }),
                writer: Arc::<NoSettlement>::clone(&no_settlement),
            }),
            validation: None,
            reservations: None,
        };
    };
    let engine = Arc::new(SpendCounterEngine {
        writes: Arc::new(SpendCounterWrites {
            layers: spend_counter_cache,
            batch: settlement_parts.batch,
            reseed: settlement_parts.reseed,
            sources: settlement_parts.sources,
        }),
    });
    let spend = SpendCounters {
        reader: Arc::<SpendCounterEngine<Memory, Rows>>::clone(&engine),
        writer: Arc::<SpendCounterEngine<Memory, Rows>>::clone(&engine),
    };
    SettlementPorts {
        settlement: Arc::<SpendCounterEngine<Memory, Rows>>::clone(&engine),
        releaser: Arc::<SpendCounterEngine<Memory, Rows>>::clone(&engine),
        spend: Some(spend),
        validation: Some(Arc::<SpendCounterEngine<Memory, Rows>>::clone(&engine)),
        reservations: Some(engine),
    }
}
