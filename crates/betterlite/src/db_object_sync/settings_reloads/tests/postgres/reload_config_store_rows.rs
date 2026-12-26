#![cfg(test)]

use betterlite_server_ops::reload_routes::ports::ReloadConfigStore;

use super::super::support::{
    BETA_HEADERS_PARAM, Harness, beta_config, dual_cache, json_data, moment,
};

const SCHEDULED: &str = r#"{"interval_hours":3,"force_reload":false}"#;
const FORCED: &str = r#"{"interval_hours":3,"force_reload":true}"#;

#[tokio::test]
async fn write_interval_then_read_schedule_round_trips() {
    let harness = Harness::start(None).await;
    let dual = dual_cache();
    let rows = harness.reloads(&dual).reload_config_rows();
    assert_eq!(ReloadConfigStore::read_schedule(&rows).await.unwrap(), None);
    ReloadConfigStore::write_interval(&rows, 6_u32)
        .await
        .unwrap();
    let written = ReloadConfigStore::read_schedule(&rows)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(written.interval_hours, Some(6_u32));
    ReloadConfigStore::clear_interval(&rows).await.unwrap();
    let cleared = ReloadConfigStore::read_schedule(&rows)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleared.interval_hours, None);
    harness.close().await;
}

#[tokio::test]
async fn record_manual_reload_counts_each_run() {
    let harness = Harness::start(None).await;
    let dual = dual_cache();
    let rows = harness.reloads(&dual).reload_config_rows();
    let first = ReloadConfigStore::record_manual_reload(&rows, moment(2))
        .await
        .unwrap();
    let second = ReloadConfigStore::record_manual_reload(&rows, moment(3))
        .await
        .unwrap();
    assert_eq!((first, second), (1_u32, 2_u32));
    let schedule = ReloadConfigStore::read_schedule(&rows)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(schedule.reload_revision, 2_u32);
    assert_eq!(schedule.last_run_at, Some(moment(3)));
    harness.close().await;
}

#[tokio::test]
async fn beta_write_read_and_delete_round_trip() {
    let harness = Harness::start(None).await;
    let dual = dual_cache();
    let rows = harness.reloads(&dual).reload_config_rows();
    assert_eq!(
        ReloadConfigStore::read_beta_config(&rows).await.unwrap(),
        None
    );
    ReloadConfigStore::write_beta_config(&rows, json_data(SCHEDULED))
        .await
        .unwrap();
    ReloadConfigStore::invalidate_beta_config(&rows)
        .await
        .unwrap();
    assert_eq!(
        ReloadConfigStore::read_beta_config(&rows).await.unwrap(),
        Some(json_data(SCHEDULED))
    );
    assert_eq!(
        beta_config(harness.database()).await,
        Some(json_data(SCHEDULED))
    );
    ReloadConfigStore::delete_beta_config(&rows).await.unwrap();
    ReloadConfigStore::invalidate_beta_config(&rows)
        .await
        .unwrap();
    assert_eq!(
        ReloadConfigStore::read_beta_config(&rows).await.unwrap(),
        None
    );
    assert_eq!(beta_config(harness.database()).await, None);
    ReloadConfigStore::delete_beta_config(&rows).await.unwrap();
    harness.close().await;
}

#[tokio::test]
async fn invalidate_evicts_the_cached_beta_row() {
    let harness = Harness::start(None).await;
    let dual = dual_cache();
    let rows = harness.reloads(&dual).reload_config_rows();
    let database = harness.database();
    database.seed_setting(BETA_HEADERS_PARAM, SCHEDULED).await;
    assert_eq!(
        ReloadConfigStore::read_beta_config(&rows).await.unwrap(),
        Some(json_data(SCHEDULED))
    );
    database.seed_setting(BETA_HEADERS_PARAM, FORCED).await;
    assert_eq!(
        ReloadConfigStore::read_beta_config(&rows).await.unwrap(),
        Some(json_data(SCHEDULED))
    );
    ReloadConfigStore::invalidate_beta_config(&rows)
        .await
        .unwrap();
    assert_eq!(
        ReloadConfigStore::read_beta_config(&rows).await.unwrap(),
        Some(json_data(FORCED))
    );
    harness.close().await;
}

#[tokio::test]
async fn a_null_beta_row_reads_as_none() {
    let harness = Harness::start(None).await;
    let dual = dual_cache();
    let rows = harness.reloads(&dual).reload_config_rows();
    harness
        .database()
        .seed_setting(BETA_HEADERS_PARAM, "null")
        .await;
    assert_eq!(
        ReloadConfigStore::read_beta_config(&rows).await.unwrap(),
        None
    );
    harness.close().await;
}
