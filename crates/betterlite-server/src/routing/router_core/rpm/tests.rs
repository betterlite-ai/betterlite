#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::types::RoutingStrategy;
use betterlite_router::router_observations::counter::{CounterError, CounterSink, Increment};
use betterlite_router::static_eligibility::rpm::{RpmCounts, RpmUsage};
use betterlite_router::usage_routing::window::{Counts, UsageWindows, WindowError};
use chrono::{TimeZone as _, Utc};

use super::RpmReads;

struct FixedCounters(BTreeMap<String, i64>);

impl CounterSink for FixedCounters {
    fn increment(&self, key: &str, _value: i64, _ttl: Duration) -> Result<(), CounterError> {
        Err(CounterError::Rejected {
            key: key.to_owned(),
        })
    }

    fn increment_pipeline(&self, _increments: &[Increment]) -> Result<(), CounterError> {
        Ok(())
    }

    fn read(&self, key: &str) -> Option<i64> {
        self.0.get(key).copied()
    }

    fn write(&self, _key: &str, _value: i64, _ttl: Option<Duration>) {}
}

struct FixedWindows {
    by_key: BTreeMap<String, Counts>,
    unavailable: bool,
}

impl UsageWindows for FixedWindows {
    fn read(&self, key: &str) -> Result<Option<Counts>, WindowError> {
        if self.unavailable {
            return Err(WindowError::Unavailable);
        }
        Ok(self.by_key.get(key).cloned())
    }

    fn write(&self, _key: &str, _counts: &Counts, _ttl_seconds: i64) -> Result<(), WindowError> {
        Ok(())
    }
}

fn counts_of(id: &str, count: i64) -> Counts {
    Counts::from([(id.to_owned(), count)])
}

fn windows(unavailable: bool) -> Arc<FixedWindows> {
    Arc::new(FixedWindows {
        by_key: BTreeMap::from([
            (String::from("g:rpm:13-07"), counts_of("dep", 6)),
            (String::from("g:rpm:13-08"), counts_of("dep", 99)),
            (String::from("h:rpm:13-07"), counts_of("dep", 77)),
            (String::from("g:tpm:13-07"), counts_of("dep", 55)),
        ]),
        unavailable,
    })
}

fn reading(strategy: RoutingStrategy) -> RpmReads {
    RpmReads::new(strategy).with_clock(Arc::new(|| {
        Utc.with_ymd_and_hms(2024, 1, 2, 13, 7, 30).unwrap()
    }))
}

fn local(count: i64) -> Arc<FixedCounters> {
    Arc::new(FixedCounters(BTreeMap::from([(
        String::from("dep"),
        count,
    )])))
}

#[test]
fn a_router_without_stores_reads_no_usage() {
    let counts = reading(RoutingStrategy::SimpleShuffle).counts("dep", "g");
    assert_eq!(counts, RpmUsage::Counted(RpmCounts::default()));
}

#[test]
fn the_local_counter_is_read_by_deployment_id() {
    let reads = reading(RoutingStrategy::SimpleShuffle).with_counters(local(4));
    assert_eq!(
        reads.counts("dep", "g"),
        RpmUsage::Counted(RpmCounts {
            local: 4,
            window: 0
        })
    );
    assert_eq!(
        reads.counts("other", "g"),
        RpmUsage::Counted(RpmCounts::default())
    );
}

#[test]
fn the_window_is_read_for_the_group_and_the_current_utc_minute() {
    let reads = reading(RoutingStrategy::SimpleShuffle).with_windows(windows(false));
    assert_eq!(
        reads.counts("dep", "g"),
        RpmUsage::Counted(RpmCounts {
            local: 0,
            window: 6
        })
    );
    assert_eq!(
        reads.counts("dep", "h"),
        RpmUsage::Counted(RpmCounts {
            local: 0,
            window: 77
        })
    );
    assert_eq!(
        reads.counts("other", "g"),
        RpmUsage::Counted(RpmCounts::default())
    );
    assert_eq!(
        reads.counts("dep", "missing"),
        RpmUsage::Counted(RpmCounts::default())
    );
}

#[test]
fn both_counts_come_back_for_the_caller_to_compare() {
    let reads = reading(RoutingStrategy::UsageBasedRouting)
        .with_counters(local(4))
        .with_windows(windows(false));
    assert_eq!(
        reads.counts("dep", "g"),
        RpmUsage::Counted(RpmCounts {
            local: 4,
            window: 6
        })
    );
}

#[test]
fn an_unavailable_window_store_reads_cold() {
    let reads = reading(RoutingStrategy::SimpleShuffle)
        .with_counters(local(4))
        .with_windows(windows(true));
    assert_eq!(
        reads.counts("dep", "g"),
        RpmUsage::Counted(RpmCounts {
            local: 4,
            window: 0
        })
    );
}

#[test]
fn usage_based_routing_v2_skips_the_whole_check() {
    let reads = reading(RoutingStrategy::UsageBasedRoutingV2)
        .with_counters(local(4))
        .with_windows(windows(false));
    assert_eq!(reads.counts("dep", "g"), RpmUsage::Skipped);
}
