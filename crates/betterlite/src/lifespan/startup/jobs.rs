mod parts;
mod tests;

use std::sync::{Arc, PoisonError};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::table_ops::TableSettings;
use betterlite_db::tool_spend::TokioPause;
use betterlite_logging::logging_service_events::pod_lock::PipelineSlot;
use betterlite_logging::prometheus_query::clock::SystemClock;
use betterlite_logging::prometheus_query::http_transport::HttpPrometheusTransport;
use betterlite_logging::prometheus_query::{PrometheusQuery, PrometheusSettings};
use betterlite_server::spend::runtime::SpendRuntimeSlot;
use betterlite_server::spend::runtime::parts::SpendFlushParts;

use self::parts::job_parts;
use super::Runner;
use super::first::First;
use super::redis::RedisSelection;
use super::runner::Assembled;
use super::sync::failures;
use crate::background_jobs::BackgroundJobInputs;
use crate::background_jobs::adapters::daily_tags::{MemoryDailyTags, RedisDailyTags};
use crate::background_jobs::adapters::fallback_stats::{
    PrometheusFallbackMetric, ProxyAlertSender,
};
use crate::background_jobs::adapters::reset_caches::ResetCaches;
use crate::background_jobs::adapters::reset_phases::{
    ResetPhaseBuild, ResetPhaseInputs, reset_phases,
};
use crate::background_jobs::adapters::spend_flush::{RuntimeSpendPass, SpendBuffer};
use crate::background_jobs::adapters::spend_logs::RuntimeSpendLogs;
use crate::background_jobs::bodies::{JobBodyInputs, SpendFlushInputs, job_handles};
use crate::background_jobs::inputs::CurrentGeneralSettings;
use crate::db_object_sync::settings_reloads::ReloadPorts;
use crate::db_object_sync::settings_reloads::config_rows::ConfigReloadRows;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::error::StepError;
use crate::lifespan::started::model_sync::ModelSync;
use crate::lifespan::sync_wiring::jobs::{JobShared, job_inputs, live_general_settings};
use crate::lifespan::sync_wiring::rollover::rollover_reader;

const STEP: &str = "register_jobs";

#[derive(Debug, thiserror::Error)]
pub(super) enum RegisterJobsError {
    #[error("the spend runtime has no flush parts to schedule the spend jobs over")]
    NoSpendFlush,
}

// the values initialize_scheduled_background_jobs reads, borrowed from start at runtime()'s position
#[derive(Clone, Copy)]
pub(super) struct JobSources<'run> {
    pub(super) first: &'run First,
    pub(super) assembled: &'run Assembled,
    pub(super) model_sync: &'run ModelSync,
    pub(super) redis: &'run RedisSelection,
    pub(super) database: &'run DatabaseHandle,
}

// LiteLLM's L1503-L1515 inputs: B10291's bodies over start's values, then B10299's job_inputs over the instances the syncs hold
pub(super) async fn registration(
    runner: &Runner<'_>,
    sources: JobSources<'_>,
) -> Result<BackgroundJobInputs, StepError> {
    let current = live_general_settings(Arc::clone(&sources.assembled.config_sync.overlay));
    let handles = job_handles(body_inputs(runner, sources, Arc::clone(&current))?);
    let parts = job_parts(runner, sources, handles, current)?;
    let (assembled, model_sync) = (sources.assembled, sources.model_sync);
    let shared = JobShared {
        values: &assembled.loaded.values,
        database: sources.database,
        deployment_sync: &model_sync.deployment_sync,
        object_sync: &assembled.config_sync.object_sync,
        overlay: &assembled.config_sync.overlay,
        environment: &assembled.shared.environment,
        config_params: &model_sync.config_params,
        router: &assembled.shared.router,
        secrets: assembled.shared.secrets.as_ref(),
        redis: sources.redis.usage.as_ref(),
        auth_cache: &assembled.shared.auth_cache.cache,
        jobs: &model_sync.job_settings,
    };
    Ok(job_inputs(&shared, parts).await)
}

fn body_inputs(
    runner: &Runner<'_>,
    sources: JobSources<'_>,
    current: CurrentGeneralSettings,
) -> Result<JobBodyInputs, StepError> {
    let JobSources {
        first,
        assembled,
        model_sync,
        database,
        ..
    } = sources;
    let shared = &assembled.shared;
    let flush = attached_flush(&first.spend_runtime)?;
    let reset = reset_phase_port(runner, sources)?;
    Ok(JobBodyInputs {
        budget_reset_settings: reset.budget_reset_settings,
        budget_phases: reset.phases,
        database: database.clone(),
        spend_runtime: Arc::clone(&first.spend_runtime),
        spend_flush: spend_flush(&first.spend_runtime, &flush),
        current_general_settings: current,
        timezones: runner.inputs.startup.timezones(),
        tasks: first.tasks.clone(),
        periodic_reloads: Arc::clone(&shared.reloads),
        reload_sources: model_sync.reload_sources.clone(),
        reload_rows: Arc::new(reload_rows(assembled, database)),
        fallback_metric: Arc::new(fallback_metric(runner, assembled)),
        model_alert: Arc::new(ProxyAlertSender {
            logging: Arc::clone(&shared.proxy_logging),
        }),
        cleanup: Arc::clone(&model_sync.cleanup_job),
    })
}

// B10388 attached the one SpendFlushParts to the installed runtime; the jobs read it and never build a second one
fn attached_flush(slot: &SpendRuntimeSlot) -> Result<Arc<SpendFlushParts>, StepError> {
    let attached = slot.get().and_then(|runtime| {
        runtime
            .flush
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    });
    attached.ok_or_else(|| StepError::new(STEP, RegisterJobsError::NoSpendFlush))
}

fn spend_flush(slot: &SpendRuntimeSlot, flush: &SpendFlushParts) -> SpendFlushInputs {
    SpendFlushInputs {
        redis_pass: Arc::new(RuntimeSpendPass {
            runtime: Arc::clone(slot),
            buffer: SpendBuffer::Redis,
        }),
        memory_pass: Arc::new(RuntimeSpendPass {
            runtime: Arc::clone(slot),
            buffer: SpendBuffer::Memory,
        }),
        redis_tags: Arc::new(RedisDailyTags {
            runtime: Arc::clone(slot),
            parts: Arc::clone(&flush.daily),
        }),
        memory_tags: Arc::new(MemoryDailyTags {
            runtime: Arc::clone(slot),
            parts: Arc::clone(&flush.daily),
        }),
        logs: Arc::new(RuntimeSpendLogs {
            runtime: Arc::clone(slot),
        }),
    }
}

// reset_budget_job's phases over the gateway caches, the leases' service pipeline and the stored budget_rollover override
fn reset_phase_port(
    runner: &Runner<'_>,
    sources: JobSources<'_>,
) -> Result<ResetPhaseBuild, StepError> {
    let config = &runner.inputs.config;
    let shared = &sources.assembled.shared;
    let caches = ResetCaches {
        spend_counters: Arc::clone(&sources.first.spend_counter_cache),
        user_api_keys: Arc::clone(&shared.auth_cache.cache),
    };
    let pipeline = PipelineSlot {
        pipeline: Arc::clone(&sources.model_sync.spend_leases.events),
    };
    let overrides = Arc::clone(&sources.assembled.config_sync.shared.runtime_overrides);
    let rollover = rollover_reader(overrides, config.sections.budget_reset.budget_rollover);
    reset_phases(ResetPhaseInputs {
        config,
        environment: &runner.inputs.environment,
        database: sources.database,
        caches: &caches,
        pipeline: &pipeline,
        rollover,
        timezones: &runner.inputs.startup.timezones(),
    })
    .map_err(|error| StepError::new(STEP, error))
}

// periodic_reload_job's rows: the object sync's write ports over the SyncValues config cache and its TTL
fn reload_rows(
    assembled: &Assembled,
    database: &DatabaseHandle,
) -> ConfigReloadRows<LocalMemoryOps> {
    let values = &assembled.loaded.values;
    ConfigReloadRows {
        handle: database.clone(),
        ports: ReloadPorts {
            clock: Arc::new(SystemWriteClock),
            pause: Arc::new(TokioPause),
            settings: TableSettings::default(),
            failures: failures(&assembled.shared.proxy_logging),
        },
        config_cache: Arc::clone(&values.config_cache),
        config_ttl_seconds: values.config_ttl_seconds,
    }
}

// the fallback statistics read PROMETHEUS_URL from the resolved environment over the chat executor's client
fn fallback_metric(runner: &Runner<'_>, assembled: &Assembled) -> PrometheusFallbackMetric {
    PrometheusFallbackMetric {
        query: PrometheusQuery {
            settings: PrometheusSettings::from_lookup(&runner.inputs.environment),
            transport: HttpPrometheusTransport {
                client: assembled.chat.client.clone(),
            },
            clock: SystemClock,
        },
    }
}
