use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_prometheus::collector_factory::collector::Collector;

use super::bounded::bounded;
use super::contracts::{BULK_NEW_USER_CONCURRENCY, TeamWrite};
use super::ports::MemberSpendInvalidation;
use crate::team_membership_effects::metric::emit_team_members_metric;

// _publish_team_writes: the roster metric first, then one B734 eviction per added (user, team); failures never undo a write
pub async fn publish_team_writes<Gauge>(
    writes: &[TeamWrite],
    gauge: Option<&GaugeField<Gauge>>,
    labels: LabelSource<'_>,
    invalidation: &dyn MemberSpendInvalidation,
) where
    Gauge: Collector + Send + Sync,
{
    for write in writes {
        if write.added.is_empty() {
            continue;
        }
        emit_team_members_metric(gauge, labels, &write.team_id, None, &write.after);
    }
    let jobs: Vec<(&str, &str)> = writes
        .iter()
        .flat_map(|write| {
            write
                .added
                .iter()
                .map(|user_id| (user_id.as_str(), write.team_id.as_str()))
        })
        .collect();
    let outcomes = bounded(
        BULK_NEW_USER_CONCURRENCY,
        jobs.iter()
            .map(|job| invalidation.invalidate(job.0, job.1))
            .collect(),
    )
    .await;
    for outcome in outcomes {
        if let Err(error) = outcome {
            tracing::warn!(
                error = error.kind(),
                "/user/bulk_new: cache eviction failed"
            );
        }
    }
}
