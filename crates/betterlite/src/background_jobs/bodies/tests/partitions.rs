use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_db::spend_partitions::calendar::{PartitionInterval, UtcPartitionClock};
use betterlite_db::spend_partitions::manager::SpendPartitionManager;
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

fn cutoff() -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap()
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
    let manager = SpendPartitionManager {
        interval: PartitionInterval::Day,
        precreate_ahead: LOOK_AHEAD,
        clock: UtcPartitionClock,
    };
    let answered = port_answers(&SpendPartitions { manager }, &mut client).await;
    assert!(!answered.partitioned);
    assert_eq!(answered.ensured, PLANNED);
    assert!(answered.dropped.is_empty());
    assert_eq!(answered.budget_reads, PLANNED.checked_add(2).unwrap());
    drop(client);
    drop(store);
    case.close().await;
}
