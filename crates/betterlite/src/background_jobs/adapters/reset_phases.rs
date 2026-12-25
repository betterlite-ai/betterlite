pub mod window_counters;

pub(crate) mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationSystemClock;
use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::budget_reset_policy::phase_draining::{ResetLimits, ResetLimitsError};
use betterlite_db::budget_reset_policy::rollover::RolloverPolicy;
use betterlite_db::budget_sweep::phase::{PhaseRunner as _, ResetPhase, SweepPhases, SweepPorts};
use betterlite_db::budget_sweep::settings::BudgetResetSettings;
use betterlite_db::database_refresh_loop::clock::SystemClock as RefreshSystemClock;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_retention::runner::clock::SystemCleanupClock;
use betterlite_logging::logging_service_events::pod_lock::PipelineSlot;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::Mutex as AsyncMutex;

use crate::background_jobs::adapters::reset_caches::ResetCaches;
use crate::background_jobs::bodies::adapters::DurationAdapter;
use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::ports::ResetPhasePort;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;
use crate::startup_checks::stores::budget_reset::BudgetResetPolicy;

pub type RolloverReader = Arc<dyn Fn() -> BoxFuture<'static, RolloverPolicy> + Send + Sync>;

pub struct ResetPhaseInputs<'borrow> {
    pub config: &'borrow Config,
    pub environment: &'borrow BTreeMap<String, String>,
    pub database: &'borrow DatabaseHandle,
    pub caches: &'borrow ResetCaches,
    pub pipeline: &'borrow PipelineSlot,
    pub rollover: RolloverReader,
    pub timezones: &'borrow TimeZoneDatabase,
}

pub struct ResetPhaseBuild {
    pub phases: Arc<SweepPhasePort>,
    pub budget_reset_settings: BudgetResetSettings,
}

#[derive(Debug, thiserror::Error)]
pub enum ResetPhasesError {
    #[error("the reset budget job limits could not be read")]
    Limits(#[source] ResetLimitsError),
}

type ProductionPorts = SweepPorts<
    BudgetResetPolicy,
    ResetCaches,
    PipelineSlot,
    PipelineSlot,
    Arc<ServingReconnect>,
    RefreshSystemClock,
    DurationAdapter,
>;

type ProductionPhases = SweepPhases<
    BudgetResetPolicy,
    ResetCaches,
    PipelineSlot,
    PipelineSlot,
    Arc<ServingReconnect>,
    RefreshSystemClock,
    DurationAdapter,
>;

pub struct SweepPhasePort {
    phases: AsyncMutex<ProductionPhases>,
    rollover: RolloverReader,
}

impl ResetPhasePort for SweepPhasePort {
    fn run(&self, phase: ResetPhase) -> BoxFuture<'_, Result<(), JobBodyError>> {
        Box::pin(async move {
            let rollover = (self.rollover)().await;
            let mut phases = self.phases.lock().await;
            phases.ports.rollover = rollover;
            match phases.run(phase).await {
                Ok(()) => Ok(()),
                Err(never) => match never {},
            }
        })
    }
}

// The one production ResetPhasePort: SweepPhases over the gateway caches, the service pipeline slot and the per-run rollover reader.
pub fn reset_phases(inputs: ResetPhaseInputs<'_>) -> Result<ResetPhaseBuild, ResetPhasesError> {
    let section = &inputs.config.sections.budget_reset;
    let mirror = BudgetResetSettings {
        timezone: section.timezone.clone(),
        reset_time_of_day: section.reset_time_of_day,
    };
    let limits =
        ResetLimits::from_environment(inputs.environment).map_err(ResetPhasesError::Limits)?;
    let phases = SweepPhases {
        settings: mirror.clone(),
        store: PostgresStore::clone(inputs.database.store.as_ref()),
        ports: production_ports(&inputs, limits),
    };
    let port = SweepPhasePort {
        phases: AsyncMutex::new(phases),
        rollover: inputs.rollover,
    };
    Ok(ResetPhaseBuild {
        phases: Arc::new(port),
        budget_reset_settings: mirror,
    })
}

fn production_ports(inputs: &ResetPhaseInputs<'_>, limits: ResetLimits) -> ProductionPorts {
    SweepPorts {
        limits,
        rollover: RolloverPolicy::default(),
        default_enduser_budget_id: inputs
            .config
            .sections
            .end_user_registry
            .max_end_user_budget_id
            .clone(),
        schedule: BudgetResetPolicy {
            settings: inputs.config.sections.budget_reset.clone(),
            database: inputs.timezones.clone(),
            clock: Arc::new(InvalidationSystemClock),
        },
        cache: ResetCaches {
            spend_counters: Arc::clone(&inputs.caches.spend_counters),
            user_api_keys: Arc::clone(&inputs.caches.user_api_keys),
        },
        failure: PipelineSlot {
            pipeline: Arc::clone(&inputs.pipeline.pipeline),
        },
        success: PipelineSlot {
            pipeline: Arc::clone(&inputs.pipeline.pipeline),
        },
        reconnect: inputs.database.reconnect.as_ref().map(Arc::clone),
        clock: RefreshSystemClock,
        durations: DurationAdapter {
            timezone: None,
            database: inputs.timezones.clone(),
            clock: Arc::new(SystemCleanupClock),
        },
    }
}
