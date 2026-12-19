use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_db::spend_partitions::calendar::{PartitionInterval, UtcPartitionClock};
use betterlite_db::spend_partitions::manager::SpendPartitionManager;
use betterlite_db::spend_retention::runner::partitions::PartitionMaintenance;
use chrono::{DateTime, Utc};
use tokio_postgres::Client;

use super::super::partitions::SpendPartitions;
use super::super::ports::PartitionPort as _;
use super::support::Case;

const LOOK_AHEAD: i64 = 2;
// ensure_partitions plans the current period and LOOK_AHEAD more, reading the budget once per planned partition
const PLANNED: usize = 3;
const BUDGET_MS: u64 = 5_000;

struct Answers {
    partitioned: bool,
    ensured: usize,
    dropped: Vec<String>,
    budget_reads: usize,
}

fn manager() -> SpendPartitionManager<UtcPartitionClock> {
    SpendPartitionManager {
        interval: PartitionInterval::Day,
        precreate_ahead: LOOK_AHEAD,
        clock: UtcPartitionClock,
    }
}

fn cutoff() -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap()
}

async fn manager_answers(
    target: &SpendPartitionManager<UtcPartitionClock>,
    client: &mut Client,
) -> Answers {
    let reads = AtomicUsize::new(0);
    let mut budget = || {
        reads.fetch_add(1, Ordering::SeqCst);
        Some(BUDGET_MS)
    };
    let partitioned = PartitionMaintenance::is_partitioned(target, client, &mut budget).await;
    let before_ensure = reads.load(Ordering::SeqCst);
    PartitionMaintenance::ensure_upcoming(target, client, &mut budget).await;
    let ensured = reads
        .load(Ordering::SeqCst)
        .checked_sub(before_ensure)
        .unwrap();
    let dropped = PartitionMaintenance::drop_expired(target, client, cutoff(), &mut budget)
        .await
        .unwrap();
    Answers {
        partitioned,
        ensured,
        dropped,
        budget_reads: reads.load(Ordering::SeqCst),
    }
}

async fn port_answers(port: &SpendPartitions, client: &mut Client) -> Answers {
    let reads = AtomicUsize::new(0);
    let mut budget = || {
        reads.fetch_add(1, Ordering::SeqCst);
        Some(BUDGET_MS)
    };
    let partitioned = port.is_partitioned(client, &mut budget).await;
    let before_ensure = reads.load(Ordering::SeqCst);
    port.ensure_upcoming(client, &mut budget).await;
    let ensured = reads
        .load(Ordering::SeqCst)
        .checked_sub(before_ensure)
        .unwrap();
    let dropped = port
        .drop_expired(client, cutoff(), &mut budget)
        .await
        .unwrap();
    Answers {
        partitioned,
        ensured,
        dropped,
        budget_reads: reads.load(Ordering::SeqCst),
    }
}

// the budget closure counts the probe, each planned partition and the partition list, so a skipped call shows
#[tokio::test]
async fn production_partitions_forward_to_the_manager() {
    let case = Case::new().await;
    let store = case.handle().store;
    let mut client = store.session().await.unwrap();
    let expected = manager_answers(&manager(), &mut client).await;
    let port = SpendPartitions { manager: manager() };
    let answered = port_answers(&port, &mut client).await;
    assert!(!expected.partitioned);
    assert_eq!(answered.partitioned, expected.partitioned);
    assert_eq!(expected.ensured, PLANNED);
    assert_eq!(answered.ensured, expected.ensured);
    assert!(expected.dropped.is_empty());
    assert_eq!(answered.dropped, expected.dropped);
    assert_eq!(expected.budget_reads, PLANNED.checked_add(2).unwrap());
    assert_eq!(answered.budget_reads, expected.budget_reads);
    drop(client);
    drop(store);
    case.close().await;
}
