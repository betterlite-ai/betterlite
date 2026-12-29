use std::iter;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::{DbRow, SettingsStore};
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::worker_heartbeat::SystemWorkerIdentity;
use betterlite_logging::logging_service_events::pod_lock::PipelineSlot;
use betterlite_router::responses_affinity::config::AFFINITY_CHECK;
use betterlite_router::static_eligibility::optional::{EnabledChecks, OptionalPreCallCheck};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_server::routing::deployment_affinity::{configured, enabled_flags};
use betterlite_server::routing::routing_budgets::logger::CALLBACK_NAME as BUDGET_LOGGER;
use betterlite_server::routing::strategy_dispatch::strategy_from_config;
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSlot};

use self::reports::FallbackReports;
use super::first::First;
use super::redis::RedisSelection;
use super::runner::Assembled;
use crate::background_jobs::BackgroundJobInputs;
use crate::background_jobs::adapters::daily_tags::{MemoryDailyTags, RedisDailyTags};
use crate::background_jobs::adapters::fallback_stats::ProxyAlertSender;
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
        let (shared, sync) = (&self.assembled.shared, &self.assembled.config_sync);
        let missing = |name| StepError::new("register_jobs", Missing(name));
        let Some(runtime) = self.first.spend_runtime.get() else {
            return Err(missing("the spend runtime"));
        };
        let Some(reload_rows) = &sync.reload_rows else {
            return Err(missing("the reload rows"));
        };
        let environment = shared.environment.lock().await.clone();
        let reset = self.reset(config, database, &environment)?;
        let body = JobBodyInputs {
            database: database.clone(),
            budget_reset_settings: reset.budget_reset_settings,
            budget_phases: reset.phases,
            spend_runtime: Arc::clone(&self.first.spend_runtime),
            spend_flush: spend_flush(&self.first.spend_runtime, runtime)?,
            current_general_settings: live_general_settings(Arc::clone(&sync.overlay)),
            timezones: self.model.job_settings.timezones.clone(),
            tasks: self.first.tasks.clone(),
            periodic_reloads: Arc::clone(&shared.reloads),
            reload_sources: self.model.reload_sources.clone(),
            reload_rows: Arc::clone(reload_rows),
            fallback_metric: Arc::new(FallbackReports::new(
                Arc::clone(&shared.environment),
                self.assembled.chat.client.clone(),
            )),
            model_alert: Arc::new(ProxyAlertSender {
                logging: Arc::clone(&shared.proxy_logging),
            }),
            cleanup: Arc::clone(&self.model.cleanup_job),
        };
        let parts = self.parts(config, body, &environment, runtime)?;
        Ok(self.bind(database, parts).await)
    }

    pub(super) async fn refresh_settings(&self, mut settings: SettingsStore) -> SettingsStore {
        let overlay = &self.assembled.config_sync.overlay;
        let current = live_general_settings(Arc::clone(overlay))().await;
        // The general row leaves the synced UI row and file-owned refresh flag in control.
        settings.apply_db_row(DbRow::GeneralSettings, current.resolved());
        settings
    }

    async fn bind(&self, database: &DatabaseHandle, parts: JobParts) -> BackgroundJobInputs {
        let shared = &self.assembled.shared;
        let sync = &self.assembled.config_sync;
        let context = JobShared {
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
        let mut inputs = job_inputs(&context, parts).await;
        // LiteLLM loads the report hour before applying the YAML environment.
        let hour = "PROMETHEUS_FALLBACK_STATS_SEND_TIME_HOURS";
        inputs.environment.remove(hour);
        if let Some(value) = self.assembled.process_environment.get(hour) {
            inputs.environment.insert(hour.to_owned(), value.clone());
        }
        inputs
    }

    fn parts(
        &self,
        config: &Config,
        body: JobBodyInputs,
        environment: &Env,
        runtime: &SpendRuntime,
    ) -> Result<JobParts, StepError> {
        let shared = &self.assembled.shared;
        let database = &body.database;
        let heartbeat = PostgresHeartbeat::new(database.clone(), None, &SystemWorkerIdentity)
            .map_err(|error| StepError::new("register_jobs", error))?;
        let loggers = Arc::new(PrometheusLoggers {
            callbacks: Arc::clone(&shared.callbacks),
        });
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let spend_lock = Arc::clone(&self.model.spend_leases.manager);
        Ok(JobParts {
            additional_caches: vec![Arc::clone(&self.first.spend_counter_cache.in_memory_cache)],
            byok_credentials: Arc::clone(&self.assembled.mcp.byok_credentials),
            logging: Arc::clone(&shared.proxy_logging),
            tasks: self.first.tasks.clone(),
            defaults: JobDefaults::from_env(environment)
                .map_err(|error| StepError::new("register_jobs", error))?,
            spend_lock,
            current_general_settings: Arc::clone(&body.current_general_settings),
            gateway_flush: gateway_flush(database, runtime, self.redis.buffer.as_deref()),
            gateway_requests: Arc::clone(&shared.gateway_requests),
            heartbeat: Arc::new(heartbeat),
            prometheus_budget: self.budget(config, database, Arc::clone(&loggers)),
            ptu_rollup: reports::ptu(self, database),
            spend_capture_rate: reports::capture(self, database, loggers, Arc::clone(&clock)),
            clock,
            spend_exports: reports::exports(self, database, config, environment),
            handles: job_handles(body),
        })
    }

    fn router_loggers(&self, config: &Config) -> Option<Vec<&'static str>> {
        self.assembled.shared.router.get()?;
        let sections = &config.sections;
        let groups = sections.routing_groups.iter().flat_map(|set| &set.groups);
        let strategies =
            groups.filter_map(|group| RoutingStrategy::parse(&group.routing_strategy).ok());
        let primary = strategy_from_config(config.router_settings.routing_strategy);
        let mut names: Vec<_> = iter::once(primary)
            .chain(strategies)
            .filter(|strategy| strategy.has_selector())
            .map(RoutingStrategy::wire_name)
            .collect();
        let budgets = &sections.budget_windows;
        if sections.routing_budgets.enabled
            || budgets.provider_budget_config.is_some()
            || budgets.tag_budget_config.is_some()
            || budgets.deployments.iter().any(|row| {
                row.max_budget.is_some_and(|amount| !amount.is_zero())
                    || row.budget_duration.is_some()
            })
        {
            names.push(BUDGET_LOGGER);
        }
        pre_call_loggers(config, &mut names);
        Some(names)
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
        let caches = ResetCaches {
            spend_counters: Arc::clone(&self.first.spend_counter_cache),
            user_api_keys: Arc::clone(&self.assembled.shared.auth_cache.cache),
        };
        let pipeline = PipelineSlot {
            pipeline: Arc::clone(&self.model.spend_leases.events),
        };
        let rollover = rollover_reader(
            Arc::clone(&self.assembled.config_sync.shared.runtime_overrides),
            config.sections.budget_reset.budget_rollover,
        );
        reset_phases(ResetPhaseInputs {
            config,
            environment,
            database,
            caches: &caches,
            pipeline: &pipeline,
            rollover,
            timezones: &self.model.job_settings.timezones,
        })
        .map_err(|error| StepError::new("register_jobs", error))
    }
}

fn pre_call_loggers(config: &Config, names: &mut Vec<&'static str>) {
    let sections = &config.sections;
    let affinity = &sections.deployment_affinity;
    let checks = affinity.optional_pre_call_checks.as_deref();
    let global = checks.unwrap_or_default();
    let mut enabled = EnabledChecks::default();
    enabled.add(&OptionalPreCallCheck::listed(global));
    let marker = sections.complexity_placement.stamps_session_marker();
    if configured(affinity, &enabled_flags(&enabled), marker) {
        names.push("deployment_affinity");
    }
    let groups = affinity.model_group_affinity_config.iter().flatten();
    let mut grouped = groups.flat_map(|(_, keys)| keys);
    let listed = checks.is_some() || names.contains(&BUDGET_LOGGER);
    let encrypted = |key: &String| key == AFFINITY_CHECK;
    if global.iter().any(encrypted) || listed && grouped.any(encrypted) {
        names.push(AFFINITY_CHECK);
    }
    let prompt = sections.prompt_affinity.prompt_caching;
    let rate = sections.model_rate_limits.enforce_model_rate_limits;
    names.extend(prompt.then_some("prompt_caching"));
    names.extend(rate.then_some("enforce_model_rate_limits"));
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
