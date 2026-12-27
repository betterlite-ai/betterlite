use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::spend_increments::SpendIncrementInput;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use betterlite_cache::configuration::cache::Cache;
use betterlite_config::spend_storage::{
    ENV_MAX_PROMPT_LENGTH, ENV_STORE_PROMPTS, SpendUpdates, runtime_max_prompt_length,
    runtime_store_prompts,
};
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::spend_bodies::session::SpendTimestamp;
use betterlite_logging::spend_sanitize::SpendSanitizePolicy;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_guardrails::failure_hook::ports::Clock;
use rust_decimal::Decimal;
use tokio::sync::Mutex;
use tokio_util::task::TaskTracker;

use crate::alerting::budget_alerts::CustomerSpend;
use crate::shared_ports::cache::ResponseCacheSlot;
use crate::spend::settlement::ports::SpendCounterIncrement;
use crate::spend_cache_update::alerts::SpendBudgetAlerts;
use crate::spend_cache_update::cache::SpendCache;
use crate::spend_cache_update::{UpdateDeps, UpdateInput, update_spend_cache};

pub type DeploymentSnapshot = Arc<dyn Fn() -> Option<Arc<dyn ServedDeployments>> + Send + Sync>;

// The local writer and collector use the same live policy for each spend event.
#[derive(Clone)]
pub struct EventPolicy {
    pub configured: SpendSanitizePolicy,
    pub environment: Arc<Mutex<BTreeMap<String, String>>>,
    pub cache: Arc<ResponseCacheSlot>,
}

impl EventPolicy {
    pub async fn snapshot(&self) -> (SpendSanitizePolicy, Option<Arc<Cache>>) {
        let environment = self.environment.lock().await;
        let value = |name| environment.get(name).map(String::as_str);
        let sanitize = SpendSanitizePolicy {
            store_bodies: runtime_store_prompts(
                self.configured.store_bodies,
                value(ENV_STORE_PROMPTS),
            ),
            max_string_length: runtime_max_prompt_length(
                self.configured.max_string_length,
                value(ENV_MAX_PROMPT_LENGTH),
            ),
        };
        drop(environment);
        (sanitize, self.cache.get())
    }
}

#[derive(Clone)]
pub struct CallbackSettings {
    pub spend_updates: SpendUpdates,
    pub policy: EventPolicy,
    pub polling: PollSettings,
    pub end_user: EndUserCostTrackingSettings,
}

// The facts _update_database_and_spend_counters writes: one row per charged request.
pub struct CallbackSpend<'spend> {
    pub kwargs: &'spend JsonObject,
    pub response: Option<&'spend Json>,
    pub response_names: &'spend [String],
    pub realtime_names: &'spend [String],
    pub response_cost: Decimal,
    pub token: Option<&'spend str>,
    pub user_id: Option<&'spend str>,
    pub end_user_id: Option<&'spend str>,
    pub team_id: Option<&'spend str>,
    pub org_id: Option<&'spend str>,
    pub project_id: Option<&'spend str>,
    pub start_time: SpendTimestamp,
    pub end_time: SpendTimestamp,
}

// db_spend_update_writer.update_database: true while this request still owns its charge.
#[async_trait]
pub trait CallbackSpendWrite: Send + Sync {
    async fn write(&self, spend: &CallbackSpend<'_>) -> bool;
}

// proxy_logging_obj.slack_alerting_instance, injected so the callback never builds alerting.
#[async_trait]
pub trait CallbackAlerts: Send + Sync {
    async fn customer_spend(&self, spend: CustomerSpend<'_>);

    async fn failed_tracking(&self, error_message: &str, failing_model: &str);
}

// asyncio.create_task(update_cache(...)): the caller owns the worker the update runs on.
pub trait SpendCacheUpdates: Send + Sync {
    fn submit(&self, input: UpdateInput);
}

// B8376's update_cache worker over one cache, its alerts and one task tracker.
pub struct WorkerCacheUpdates {
    pub cache: Arc<dyn SpendCache>,
    pub alerts: Arc<dyn SpendBudgetAlerts>,
    pub tasks: TaskTracker,
    pub clock: Arc<dyn Clock>,
}

impl SpendCacheUpdates for WorkerCacheUpdates {
    fn submit(&self, input: UpdateInput) {
        let deps = UpdateDeps {
            cache: Arc::clone(&self.cache),
            alerts: Arc::clone(&self.alerts),
            tasks: self.tasks.clone(),
            clock: Arc::clone(&self.clock),
        };
        let tasks = self.tasks.clone();
        tasks.spawn(async move {
            if let Err(error) = update_spend_cache(&input, &deps).await {
                tracing::warn!(%error, "spend tracking cache update failed");
            }
        });
    }
}

// increment_spend_counters behind an object-safe port; the settlement coordinator needs a Sized counter set.
pub trait CallbackCounters: Send + Sync {
    fn increment<'call>(
        &'call self,
        input: &'call SpendIncrementInput<'call>,
    ) -> Pin<Box<dyn Future<Output = Result<(), SpendIncrementError>> + Send + 'call>>;
}

impl<Counters> CallbackCounters for Counters
where
    Counters: SpendCounterIncrement + Send,
{
    fn increment<'call>(
        &'call self,
        input: &'call SpendIncrementInput<'call>,
    ) -> Pin<Box<dyn Future<Output = Result<(), SpendIncrementError>> + Send + 'call>> {
        Box::pin(SpendCounterIncrement::increment(self, input))
    }
}

// The coordinator's generic bound over the object-safe port, so the callback keeps one concrete type.
pub struct CounterAdapter<'counters> {
    pub counters: &'counters dyn CallbackCounters,
}

impl SpendCounterIncrement for CounterAdapter<'_> {
    async fn increment(&self, input: &SpendIncrementInput<'_>) -> Result<(), SpendIncrementError> {
        CallbackCounters::increment(self.counters, input).await
    }
}
