use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::session::PostgresStore;

use super::spend::{SpendCache, SpendSender, SystemSpendClock, hours_in_a_day};
use crate::alerting::spend_report_jobs::SpendJobTarget;
use crate::alerting::spend_reports::SpendReports;
use crate::alerting::user_spend_alerts::UserSpendAlerts;
use crate::alerting::user_spend_alerts::postgres::PgUserSpendSource;
use crate::proxy_logging::state::ProxyLogging;
use crate::spend::estimates::report::SpendReportSource;
use crate::spend::estimates::report::postgres::PostgresSpendReportStore;

// The three SlackAlerting methods the spend jobs call, each built over the alerting settings current at that run.
pub struct SpendReportTarget {
    pub logging: Arc<ProxyLogging>,
    pub db: Option<Arc<PostgresStore>>,
}

impl SpendReportTarget {
    fn reports(&self) -> SpendReports<SpendCache, SpendSender, SystemSpendClock> {
        let runtime = self.logging.slack_alerting();
        let source = self.db.as_ref().map(|store| {
            let report: Box<dyn SpendReportSource> = Box::new(PostgresSpendReportStore {
                store: PostgresStore::clone(store),
            });
            report
        });
        SpendReports {
            alerting: self.logging.alerting(),
            alert_types: self.logging.alert_types(),
            alerting_args: self.logging.alerting_args(),
            hours_in_a_day: hours_in_a_day(runtime.snapshot().delivery.environment.as_ref()),
            cache: SpendCache {
                cache: self.logging.internal_usage_cache(),
            },
            sender: SpendSender { runtime },
            source,
            clock: SystemSpendClock,
        }
    }
}

#[async_trait]
impl SpendJobTarget for SpendReportTarget {
    async fn weekly_spend_report(&self, time_range: &str) {
        self.reports()
            .send_weekly_spend_report(Some(time_range))
            .await;
    }

    async fn monthly_spend_report(&self) {
        self.reports().send_monthly_spend_report().await;
    }

    // LiteLLM schedules this job only with a database, so without one there is nothing to run
    async fn user_spend_alerts(&self, has_database: bool) {
        let Some(store) = &self.db else {
            return;
        };
        // both producers run on the same live settings and ports, so the user pass takes them from the report's build
        let reports = self.reports();
        let alerts = UserSpendAlerts {
            alerting: reports.alerting,
            alert_types: reports.alert_types,
            alerting_args: reports.alerting_args,
            hours_in_a_day: reports.hours_in_a_day,
            cache: reports.cache,
            sender: reports.sender,
            source: PgUserSpendSource {
                store: PostgresStore::clone(store),
            },
            clock: reports.clock,
        };
        alerts.send_user_spend_alerts(has_database).await;
    }
}
