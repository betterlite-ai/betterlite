use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::health_check_rows::HealthCheckRow;
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_db::search_tools::convert::isoformat;
use betterlite_server_management::list_api::memory::PageEnricher;
use betterlite_server_management::model_management::group_info::ModelGroupInfoProxy;
use chrono::{DateTime, Utc};

use super::ports::HealthSnapshots;

// The latest health check row as the hub reads it: model_id keys the legacy map, model_name the v1 page.
#[derive(Clone, Debug, PartialEq)]
pub struct HealthCheck {
    pub model_name: String,
    pub model_id: Option<String>,
    pub status: String,
    pub response_time_ms: Option<f64>,
    pub checked_at: Option<DateTime<Utc>>,
}

// The three health fields a hub row carries, already in wire form.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HealthSnapshot {
    pub(crate) status: Option<String>,
    pub(crate) response_time_ms: Option<f64>,
    pub(crate) checked_at: Option<String>,
}

// PrismaHealthSnapshotLookup over B7640's fetch functions, which log and return no rows on a store read failure.
pub struct DatabaseHealthSnapshots {
    pub rows: HealthCheckRows,
}

#[async_trait]
impl HealthSnapshots for DatabaseHealthSnapshots {
    async fn latest(&self) -> Vec<HealthCheck> {
        let rows = self.rows.fetch_latest().await;
        rows.iter().map(health_check_from_row).collect()
    }

    async fn latest_for_models(&self, model_names: &[String]) -> Vec<HealthCheck> {
        let rows = self.rows.fetch_latest_for_models(model_names).await;
        rows.iter().map(health_check_from_row).collect()
    }
}

// A Prisma LatestHealthCheckRow, cut down to the fields the hub serves.
#[must_use]
pub fn health_check_from_row(row: &HealthCheckRow) -> HealthCheck {
    HealthCheck {
        model_name: row.model_name.clone(),
        model_id: row.model_id.clone(),
        status: row.status.clone(),
        response_time_ms: row.response_time_ms,
        checked_at: Some(row.checked_at),
    }
}

// The legacy route's health map: model_id when it has one, model_name always, and the last row wins a key.
#[must_use]
pub(crate) fn legacy_health_map(checks: &[HealthCheck]) -> BTreeMap<String, HealthSnapshot> {
    let mut map = BTreeMap::new();
    for check in checks {
        let key = check
            .model_id
            .as_deref()
            .filter(|model_id| !model_id.is_empty())
            .unwrap_or_else(|| check.model_name.as_str());
        if key.is_empty() {
            continue;
        }
        let snapshot = snapshot(check);
        map.insert(key.to_owned(), snapshot.clone());
        if !check.model_name.is_empty() {
            map.insert(check.model_name.clone(), snapshot);
        }
    }
    map
}

// The legacy route attaches only to a row whose model_group matches a key and never fails on a raised lookup.
pub(crate) fn attach_legacy_health(rows: &mut [ModelGroupInfoProxy], checks: &[HealthCheck]) {
    let map = legacy_health_map(checks);
    for row in rows {
        if let Some(snapshot) = map.get(&row.model_group) {
            row.health_status = snapshot.status.clone();
            row.health_response_time = snapshot.response_time_ms;
            row.health_checked_at = snapshot.checked_at.clone();
        }
    }
}

// PrismaHealthSnapshotLookup.latest_for: one snapshot per model_name, the last row winning a repeated name.
#[must_use]
pub(crate) fn snapshot_map(checks: &[HealthCheck]) -> BTreeMap<String, HealthSnapshot> {
    let mut map = BTreeMap::new();
    for check in checks {
        map.insert(check.model_name.clone(), snapshot(check));
    }
    map
}

// _with_health: a row with no check for its group keeps every health field absent.
#[must_use]
pub(crate) fn with_health(
    row: ModelGroupInfoProxy,
    health: Option<&HealthSnapshot>,
) -> ModelGroupInfoProxy {
    let Some(health) = health else {
        return row;
    };
    ModelGroupInfoProxy {
        health_status: health.status.clone(),
        health_response_time: health.response_time_ms,
        health_checked_at: health.checked_at.clone(),
        ..row
    }
}

// HealthEnricher: resolves exactly the page's model groups, which is the page and never the match set.
pub(crate) fn health_enricher(
    health: Arc<dyn HealthSnapshots>,
) -> PageEnricher<ModelGroupInfoProxy> {
    Arc::new(move |rows| {
        let health = Arc::clone(&health);
        Box::pin(async move { enrich(health.as_ref(), rows).await })
    })
}

async fn enrich(
    health: &dyn HealthSnapshots,
    rows: Vec<ModelGroupInfoProxy>,
) -> Vec<ModelGroupInfoProxy> {
    let names: Vec<String> = rows.iter().map(|row| row.model_group.clone()).collect();
    let snapshots = snapshot_map(&health.latest_for_models(&names).await);
    rows.into_iter()
        .map(|row| {
            let row_snapshot = snapshots.get(&row.model_group);
            with_health(row, row_snapshot)
        })
        .collect()
}

#[must_use]
fn snapshot(check: &HealthCheck) -> HealthSnapshot {
    HealthSnapshot {
        status: Some(check.status.clone()),
        response_time_ms: check.response_time_ms,
        checked_at: check.checked_at.map(isoformat),
    }
}
