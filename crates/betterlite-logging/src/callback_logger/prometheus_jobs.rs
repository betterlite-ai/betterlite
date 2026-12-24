use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use futures_util::future::BoxFuture;
use rust_decimal::Decimal;

// what initialize_remaining_budget_metrics reads from the proxy: prisma_client, the spend writer's pod lock and max_end_user_budget_id
pub struct BudgetRefreshTarget<'job> {
    pub store: &'job PostgresStore,
    pub lock: Option<&'job PodLockManager<RedisLockCache>>,
    pub default_budget_id: Option<&'job str>,
}

// the PrometheusLogger methods the scheduled jobs call, looked up on every run as get_custom_loggers_for_type does
pub trait PrometheusJobs: Send + Sync {
    fn set_spend_capture_rate(&self, api_provider: &str, capture_rate: Option<Decimal>);

    fn refresh_budget_metrics<'job>(
        &'job self,
        target: BudgetRefreshTarget<'job>,
    ) -> BoxFuture<'job, ()>;
}
