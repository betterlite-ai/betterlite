pub(crate) mod adapters;
pub mod error;
pub mod finops;
pub mod inputs;
pub mod jobs;
mod locks;
pub mod partitions;
pub mod ports;
mod tests;
mod trigger;

use std::sync::Arc;

use self::jobs::fallback_stats::fallback_stats_factory;
use self::jobs::periodic_reload::periodic_reload_job;
use self::jobs::{budget_reset_factory, spend_handles};
use crate::background_jobs::inputs::BackgroundJobHandles;

pub type JobBodyError = error::JobBodyError;
pub type JobBodyInputs = inputs::JobBodyInputs;
pub type SpendFlushInputs = inputs::SpendFlushInputs;

#[must_use]
pub fn job_handles(inputs: inputs::JobBodyInputs) -> BackgroundJobHandles {
    let (update_spend, update_daily_tag_spend, spend_logs_monitor) = spend_handles(&inputs);
    BackgroundJobHandles {
        budget_reset: budget_reset_factory(
            inputs.budget_reset_settings,
            inputs.budget_phases,
            Arc::clone(&inputs.database.store),
            inputs.tasks.clone(),
        ),
        update_spend,
        update_daily_tag_spend,
        spend_logs_monitor,
        periodic_reload: periodic_reload_job(
            inputs.periodic_reloads,
            inputs.reload_sources,
            inputs.reload_rows,
            Arc::clone(&inputs.current_general_settings),
        ),
        fallback_stats: fallback_stats_factory(inputs.fallback_metric, inputs.model_alert),
        cleanup: inputs.cleanup,
    }
}
