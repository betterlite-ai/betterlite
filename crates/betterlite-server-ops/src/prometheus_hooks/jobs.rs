use std::time::Instant;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_logging::callback_logger::prometheus_jobs::{BudgetRefreshTarget, PrometheusJobs};
use betterlite_logging::prometheus::budget_gauges::customer::BudgetGaugeClock;
use betterlite_logging::prometheus_usage::capture_rate::set_spend_capture_rate;
use betterlite_server_spend::prometheus_budget_refresh::counts::CountGauges;
use betterlite_server_spend::prometheus_budget_refresh::postgres_source::PostgresBudgetPageSource;
use betterlite_server_spend::prometheus_budget_refresh::refresh::{
    BudgetRefresh, BudgetRefreshLock, refresh_remaining_budgets,
};
use betterlite_server_spend::prometheus_budget_refresh::source::BudgetPageSource;
use chrono::Utc;
use futures_util::future::BoxFuture;
use rust_decimal::Decimal;

use super::hooks::PrometheusHooks;

mod tests;

impl PrometheusJobs for PrometheusHooks {
    fn set_spend_capture_rate(&self, api_provider: &str, capture_rate: Option<Decimal>) {
        let written = set_spend_capture_rate(
            &self.metrics(),
            api_provider,
            capture_rate,
            &self.settings.labels,
            self.settings.end_user,
        );
        if let Err(error) = written {
            tracing::error!(
                "Prometheus: the spend capture rate for {api_provider} was not set: {error}"
            );
        }
    }

    fn refresh_budget_metrics<'job>(
        &'job self,
        target: BudgetRefreshTarget<'job>,
    ) -> BoxFuture<'job, ()> {
        Box::pin(refresh_budgets(self, target))
    }
}

// a store without a pool is LiteLLM's prisma_client None, so every entity logs its skip instead of a failed read
async fn refresh_budgets(hooks: &PrometheusHooks, target: BudgetRefreshTarget<'_>) {
    let collectors = hooks.collectors.as_ref();
    let availability = Availability::default();
    let pages = PostgresBudgetPageSource {
        client: PrismaClient {
            writer: target.store,
            reader: target.store,
            availability: &availability,
        },
    };
    let refresh = BudgetRefresh {
        gauges: &hooks.budget_lookups.gauges,
        counts: CountGauges {
            total_users: &collectors.litellm_total_users_metric,
            active_users: &collectors.litellm_active_users_metric,
            teams: &collectors.litellm_teams_count_metric,
        },
        source: target
            .store
            .pool
            .as_ref()
            .map(|_pool| -> &dyn BudgetPageSource { &pages }),
        lookups: hooks.budget_lookups.lookups.as_ref(),
        default_budget_id: target.default_budget_id,
        labels: &hooks.settings.labels,
        end_user_settings: hooks.settings.end_user,
        tracker: &collectors.bounded_series_tracker,
        limits: &hooks.settings.limits,
        clock: BudgetGaugeClock {
            reset: Utc::now(),
            monotonic: Instant::now(),
        },
        lock: target
            .lock
            .map(|manager| -> &dyn BudgetRefreshLock { manager }),
    };
    refresh_remaining_budgets(&refresh).await;
}
