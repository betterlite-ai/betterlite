use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::prometheus_budget_refresh::Settings as PrometheusBudgetSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::prometheus_jobs::BudgetRefreshTarget;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_models::capture_rate::alert::provider_name;
use betterlite_models::capture_rate::settings::SpendCaptureProvider;
use betterlite_server::spend::capture_rate::CaptureRatePublisher;
use rust_decimal::Decimal;

use super::super::inputs::PrometheusBudget;
use crate::job_scheduler::{BoxFuture, JobFn};

mod tests;

// get_custom_loggers_for_type over litellm.callbacks, success_callback and failure_callback, read again on every run
pub struct PrometheusLoggers {
    pub callbacks: Arc<RwLock<CallbackRegistry>>,
}

impl PrometheusLoggers {
    // the guard covers only the Arc clones, so no set_spend_capture_rate or refresh await runs under it
    fn registered(&self) -> Vec<Arc<dyn CallbackLogger>> {
        let registry = self
            .callbacks
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let listed = [CallbackPhase::Success, CallbackPhase::Failure]
            .into_iter()
            .flat_map(|phase| registry.loggers(phase));
        let mut found: Vec<Arc<dyn CallbackLogger>> = Vec::new();
        for logger in listed {
            let known = found.iter().any(|seen| Arc::ptr_eq(seen, &logger));
            if logger.prometheus_jobs().is_some() && !known {
                found.push(logger);
            }
        }
        drop(registry);
        found
    }
}

impl CaptureRatePublisher for PrometheusLoggers {
    fn publish(&self, provider: SpendCaptureProvider, rate: Option<Decimal>) {
        let api_provider = provider_name(provider);
        for logger in self.registered() {
            if let Some(jobs) = logger.prometheus_jobs() {
                jobs.set_spend_capture_rate(api_provider, rate);
            }
        }
    }
}

struct BudgetJob {
    loggers: Arc<PrometheusLoggers>,
    store: Arc<PostgresStore>,
    lock: Arc<PodLockManager<RedisLockCache>>,
    default_budget_id: Option<String>,
}

impl BudgetJob {
    // LiteLLM schedules the first PrometheusLogger's initialize_remaining_budget_metrics, so only that one refreshes
    async fn refresh(&self) {
        let loggers = self.loggers.registered();
        let Some(jobs) = loggers.iter().find_map(|logger| logger.prometheus_jobs()) else {
            tracing::debug!("found 0 prometheus loggers");
            return;
        };
        let target = BudgetRefreshTarget {
            store: self.store.as_ref(),
            lock: Some(self.lock.as_ref()),
            default_budget_id: self.default_budget_id.as_deref(),
        };
        jobs.refresh_budget_metrics(target).await;
    }
}

// initialize_budget_metrics_cron_job is added only when prometheus_initialize_budget_metrics is True
#[must_use]
pub fn prometheus_budget(
    settings: PrometheusBudgetSettings,
    loggers: Arc<PrometheusLoggers>,
    store: Arc<PostgresStore>,
    lock: Arc<PodLockManager<RedisLockCache>>,
    default_budget_id: Option<String>,
) -> PrometheusBudget {
    if !settings.initialize_budget_metrics {
        return PrometheusBudget {
            settings,
            refresh: None,
        };
    }
    let job = Arc::new(BudgetJob {
        loggers,
        store,
        lock,
        default_budget_id,
    });
    let refresh: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
        let run = Arc::clone(&job);
        Box::pin(async move { run.refresh().await })
    });
    PrometheusBudget {
        settings,
        refresh: Some(refresh),
    }
}
