use std::sync::{Arc, PoisonError};

use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::worker_heartbeat::SystemWorkerIdentity;
use betterlite_logging::logging_service_events::pod_lock::PipelineSlot;
use betterlite_logging::prometheus_query::clock::SystemClock as QueryClock;
use betterlite_logging::prometheus_query::http_transport::HttpPrometheusTransport;
use betterlite_logging::prometheus_query::{PrometheusQuery, PrometheusSettings};
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSlot};

use super::first::First;
use super::redis::RedisSelection;
use super::runner::Assembled;
use crate::background_jobs::BackgroundJobInputs;
use crate::background_jobs::adapters::daily_tags::{MemoryDailyTags, RedisDailyTags};
use crate::background_jobs::adapters::fallback_stats::{
    PrometheusFallbackMetric, ProxyAlertSender,
};
use crate::background_jobs::adapters::prometheus_jobs::{PrometheusLoggers, prometheus_budget};
use crate::background_jobs::adapters::reset_caches::ResetCaches;
use crate::background_jobs::adapters::reset_phases::{
    ResetPhaseBuild, ResetPhaseInputs, reset_phases,
};
use crate::background_jobs::adapters::spend_flush::{RuntimeSpendPass, SpendBuffer};
use crate::background_jobs::adapters::spend_logs::RuntimeSpendLogs;
use crate::background_jobs::bodies::{JobBodyInputs, SpendFlushInputs, job_handles};
use crate::background_jobs::heartbeat::PostgresHeartbeat;
use crate::background_jobs::inputs::PrometheusBudget;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::{Clock, SystemClock};
use crate::lifespan::error::StepError;
use crate::lifespan::ports::Env;
use crate::lifespan::production::shutdown_ports::gateway_flush;
use crate::lifespan::started::model_sync::ModelSync;
use crate::lifespan::sync_wiring::jobs::{JobParts, JobShared, job_inputs, live_general_settings};
use crate::lifespan::sync_wiring::rollover::rollover_reader;

mod reports;
mod tests;

#[derive(Debug, thiserror::Error)]
#[error("the database jobs require {0}")]
struct Missing(&'static str);

pub(super) struct Jobs<'run> {
    pub(super) first: &'run First,
    pub(super) assembled: &'run Assembled,
    pub(super) model: &'run ModelSync,
    pub(super) redis: &'run RedisSelection,
}

impl Jobs<'_> {
    pub(super) async fn inputs(
        &self,
        config: &Config,
        database: &DatabaseHandle,
    ) -> Result<BackgroundJobInputs, StepError> {
        let shared = &self.assembled.shared;
        let sync = &self.assembled.config_sync;
        let ports = JobShared {
            values: &self.assembled.loaded.values,
            database,
            deployment_sync: &self.model.deployment_sync,
            object_sync: &sync.object_sync,
            overlay: &sync.overlay,
            environment: &shared.environment,
            config_params: &self.model.config_params,
            router: &shared.router,
            secrets: &shared.secrets,
            redis: self.redis.usage.as_ref(),
            auth_cache: &shared.auth_cache.cache,
            jobs: &self.model.job_settings,
        };
        let environment = shared.environment.lock().await.clone();
        let runtime = self
            .first
            .spend_runtime
            .get()
            .ok_or_else(|| StepError::new("register_jobs", Missing("the spend runtime")))?;
        let parts = self.parts(config, database, environment, runtime)?;
        Ok(job_inputs(&ports, parts).await)
    }

    fn parts(
        &self,
        config: &Config,
        database: &DatabaseHandle,
        environment: Env,
        runtime: &SpendRuntime,
    ) -> Result<JobParts, StepError> {
        let shared = &self.assembled.shared;
        let body = self.body(config, database, &environment, runtime)?;
        let heartbeat = PostgresHeartbeat::new(database.clone(), None, &SystemWorkerIdentity)
            .map_err(|error| StepError::new("register_jobs", error))?;
        let loggers = Arc::new(PrometheusLoggers {
            callbacks: Arc::clone(&shared.callbacks),
        });
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let logging = &shared.proxy_logging;
        let spend_lock = Arc::clone(&self.model.spend_leases.manager);
        Ok(JobParts {
            additional_caches: vec![Arc::clone(&self.first.spend_counter_cache.in_memory_cache)],
            byok_credentials: Arc::clone(&self.assembled.mcp.byok_credentials),
            logging: Arc::clone(logging),
            slack_alerting: logging.alerting().map(|_| logging.alerting_args()),
            tasks: self.first.tasks.clone(),
            defaults: JobDefaults::from_env(&environment)
                .map_err(|error| StepError::new("register_jobs", error))?,
            spend_lock,
            current_general_settings: Arc::clone(&body.current_general_settings),
            gateway_flush: gateway_flush(database, runtime, self.redis.buffer.as_deref()),
            gateway_requests: Arc::clone(&shared.gateway_requests),
            handles: job_handles(body),
            heartbeat: Arc::new(heartbeat),
            prometheus_budget: self.budget(config, database, Arc::clone(&loggers)),
            ptu_rollup: self.ptu(config, database),
            spend_capture_rate: self.capture(database, loggers, Arc::clone(&clock)),
            clock,
            spend_exports: self.exports(database, environment),
        })
    }

    fn budget(
        &self,
        config: &Config,
        database: &DatabaseHandle,
        loggers: Arc<PrometheusLoggers>,
    ) -> PrometheusBudget {
        let sections = &config.sections;
        prometheus_budget(
            sections.prometheus_budget_refresh,
            loggers,
            RoutedStores::from(database),
            Arc::clone(&self.model.spend_leases.manager),
            sections.end_user_registry.max_end_user_budget_id.clone(),
        )
    }

    fn reset(
        &self,
        config: &Config,
        database: &DatabaseHandle,
        environment: &Env,
    ) -> Result<ResetPhaseBuild, StepError> {
        let sync = &self.assembled.config_sync;
        let shared = &self.assembled.shared;
        let timezones = &self.model.job_settings.timezones;
        let caches = ResetCaches {
            spend_counters: Arc::clone(&self.first.spend_counter_cache),
            user_api_keys: Arc::clone(&shared.auth_cache.cache),
        };
        let pipeline = PipelineSlot {
            pipeline: Arc::clone(&self.model.spend_leases.events),
        };
        let rollover = rollover_reader(
            Arc::clone(&sync.shared.runtime_overrides),
            config.sections.budget_reset.budget_rollover,
        );
        reset_phases(ResetPhaseInputs {
            config,
            environment,
            database,
            caches: &caches,
            pipeline: &pipeline,
            rollover,
            timezones,
        })
        .map_err(|error| StepError::new("register_jobs", error))
    }

    fn body(
        &self,
        config: &Config,
        database: &DatabaseHandle,
        environment: &Env,
        runtime: &SpendRuntime,
    ) -> Result<JobBodyInputs, StepError> {
        let sync = &self.assembled.config_sync;
        let shared = &self.assembled.shared;
        let timezones = &self.model.job_settings.timezones;
        let reset = self.reset(config, database, environment)?;
        let reload_rows = sync
            .reload_rows
            .as_ref()
            .ok_or_else(|| StepError::new("register_jobs", Missing("the reload rows")))?;
        Ok(JobBodyInputs {
            database: database.clone(),
            budget_reset_settings: reset.budget_reset_settings,
            budget_phases: reset.phases,
            spend_runtime: Arc::clone(&self.first.spend_runtime),
            spend_flush: spend_flush(&self.first.spend_runtime, runtime)?,
            current_general_settings: live_general_settings(Arc::clone(&sync.overlay)),
            timezones: timezones.clone(),
            tasks: self.first.tasks.clone(),
            periodic_reloads: Arc::clone(&shared.reloads),
            reload_sources: self.model.reload_sources.clone(),
            reload_rows: Arc::clone(reload_rows),
            fallback_metric: Arc::new(PrometheusFallbackMetric {
                query: PrometheusQuery {
                    settings: PrometheusSettings::from_lookup(environment),
                    transport: HttpPrometheusTransport {
                        client: self.assembled.chat.client.clone(),
                    },
                    clock: QueryClock,
                },
            }),
            model_alert: Arc::new(ProxyAlertSender {
                logging: Arc::clone(&shared.proxy_logging),
            }),
            cleanup: Arc::clone(&self.model.cleanup_job),
        })
    }
}

fn spend_flush(
    slot: &SpendRuntimeSlot,
    runtime: &SpendRuntime,
) -> Result<SpendFlushInputs, StepError> {
    let daily = runtime
        .flush
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|flush| Arc::clone(&flush.daily))
        .ok_or_else(|| StepError::new("register_jobs", Missing("the attached flush parts")))?;
    let pass = |buffer| {
        Arc::new(RuntimeSpendPass {
            runtime: Arc::clone(slot),
            buffer,
        })
    };
    Ok(SpendFlushInputs {
        redis_pass: pass(SpendBuffer::Redis),
        memory_pass: pass(SpendBuffer::Memory),
        redis_tags: Arc::new(RedisDailyTags {
            runtime: Arc::clone(slot),
            parts: Arc::clone(&daily),
        }),
        memory_tags: Arc::new(MemoryDailyTags {
            runtime: Arc::clone(slot),
            parts: daily,
        }),
        logs: Arc::new(RuntimeSpendLogs {
            runtime: Arc::clone(slot),
        }),
    })
}
