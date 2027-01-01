use std::collections::BTreeMap;
use std::slice;
use std::sync::{Arc, Mutex};

use betterlite_config::loader::ConfigLoader;
use opentelemetry::Context;
use rstest::rstest;

use super::support::{
    BreakerTestClock, MemoryStore, TestClock, counter, key, keys, read_keys, read_once, real_store,
    seed, seed_remote, tier, tier_capped, tiers, usage, values,
};
use crate::cooldown_decisions::config::cooldown_settings;
use crate::cooldown_state::cooldown::CooldownCache;
use crate::cooldown_state::health::HealthSnapshot;
use crate::cooldown_state::record::{CooldownRecord, KEY_PREFIX, KEY_SUFFIX};
use crate::cooldown_state::store::StoreCooldowns;
use crate::routing_read_batch::local::{
    BackfillLimit, DEFAULT_LOCAL_TTL_SECONDS, DEFAULT_MAX_LAST_READS, DEFAULT_MAX_LOCAL_ENTRIES,
    DEFAULT_READ_EXPIRY_SECONDS, LocalEntry, LocalTier, ReadTierSettings, TierState,
};
use crate::routing_read_batch::read::apply_prefetched;
use crate::routing_read_batch::store::ReadWarning;
use crate::routing_read_batch::{RequestReads, RoutingPrefetch, RoutingReadBatch};
use crate::routing_state_store::test_support::FakeRedis;
use crate::routing_value_store::RouteKey;

pub(crate) async fn run(name: &str) {
    match name {
        "reservation_is_due_at_the_exact_expiry" => reservation_is_due_at_the_exact_expiry(),
        "reservation_age_is_the_elapsed_time" => reservation_age_is_the_elapsed_time(),
        "default_read_expiry_is_ten_seconds" => default_read_expiry_is_ten_seconds(),
        "take_requires_every_needed_key" => take_requires_every_needed_key(),
        "take_releases_a_short_prefetch" => take_releases_a_short_prefetch(),
        "local_entries_are_capped" => local_entries_are_capped(),
        "last_reads_are_capped" => last_reads_are_capped(),
        "apply_prefetched_requires_a_covered_key" => apply_prefetched_requires_a_covered_key(),
        "local_value_is_readable_at_its_exact_expiry" => {
            local_value_is_readable_at_its_exact_expiry();
        }
        "default_local_ttl_is_six_hundred_seconds" => {
            default_local_ttl_is_six_hundred_seconds();
        }
        "backfill_ttl_comes_from_the_tier" => backfill_ttl_comes_from_the_tier(),
        "empty_keys_never_arm_or_read" => empty_keys_never_arm_or_read().await,
        "usage_without_keys_still_tracks_the_selector" => {
            usage_without_keys_still_tracks_the_selector().await;
        }
        "circuit_open_keeps_the_local_values" => circuit_open_keeps_the_local_values().await,
        "unavailable_keeps_the_reservation" => unavailable_keeps_the_reservation().await,
        "an_absent_remote_value_still_consumes_the_prefetch" => {
            an_absent_remote_value_still_consumes_the_prefetch().await;
        }
        "duplicate_cooldown_keys_are_read_once" => duplicate_cooldown_keys_are_read_once().await,
        "real_store_opens_the_circuit_and_releases" => {
            real_store_opens_the_circuit_and_releases().await;
        }
        "real_store_keeps_the_reservation_when_unavailable" => {
            real_store_keeps_the_reservation_when_unavailable().await;
        }
        "real_store_serves_a_recovered_probe" => real_store_serves_a_recovered_probe().await,
        _ => panic!("unknown case {name}"),
    }
}

fn reservation_is_due_at_the_exact_expiry() {
    let clock = TestClock::new();
    let first = key("a");
    let cooldown = tier(&clock, None, 5.0);
    assert_eq!(
        cooldown.prepare(slice::from_ref(&first)).reservation.due,
        vec![first.clone()]
    );
    clock.set(4.999_f64);
    assert!(
        cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .is_empty()
    );
    clock.set(5.0_f64);
    assert_eq!(
        cooldown.prepare(slice::from_ref(&first)).reservation.due,
        vec![first]
    );
}

fn reservation_age_is_the_elapsed_time() {
    let clock = TestClock::new();
    let first = key("a");
    let cooldown = tier(&clock, None, 10.0);
    cooldown
        .state
        .lock()
        .unwrap()
        .last_reads
        .insert(first.clone(), 100.0_f64);
    clock.set(105.0_f64);
    assert!(
        cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .is_empty()
    );
    clock.set(110.0_f64);
    assert_eq!(
        cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .len(),
        1
    );
}

fn default_read_expiry_is_ten_seconds() {
    assert_eq!(DEFAULT_READ_EXPIRY_SECONDS.to_bits(), 10.0_f64.to_bits());
    let clock = TestClock::new();
    let first = key("a");
    let cooldown = tier(&clock, None, DEFAULT_READ_EXPIRY_SECONDS);
    assert_eq!(
        cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .len(),
        1
    );
    clock.set(9.999_f64);
    assert!(
        cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .is_empty()
    );
    clock.set(10.0_f64);
    assert_eq!(
        cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .len(),
        1
    );
}

fn take_requires_every_needed_key() {
    let clock = TestClock::new();
    let first = key("a");
    let second = key("b");
    let tiers = tiers(tier(&clock, None, 10.0), None);
    let mut request = RequestReads::default();
    assert!(RoutingPrefetch::arm(
        &read_keys(vec![first.clone()], None),
        &tiers,
        true,
        &mut request,
    ));
    assert!(request.take(slice::from_ref(&first)).is_some());
    assert!(RoutingPrefetch::arm(
        &read_keys(vec![first.clone()], None),
        &tiers,
        true,
        &mut request,
    ));
    assert!(request.take(&[first.clone(), second]).is_none());
    assert_eq!(
        tiers
            .cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .len(),
        1
    );
}

fn take_releases_a_short_prefetch() {
    let clock = TestClock::new();
    let first = key("a");
    let tiers = tiers(tier(&clock, None, 10.0), None);
    let mut request = RequestReads::default();
    assert!(RoutingPrefetch::arm(
        &read_keys(vec![first.clone()], None),
        &tiers,
        true,
        &mut request,
    ));
    assert!(request.take(&[first.clone(), key("b")]).is_none());
    assert_eq!(
        tiers
            .cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .len(),
        1
    );
}

fn local_value_is_readable_at_its_exact_expiry() {
    let clock = TestClock::new();
    let first = key("a");
    let cooldown = tier(&clock, Some(10.0_f64), 10.0);
    seed(&cooldown, &first, counter(1));
    clock.set(10.0_f64);
    assert_eq!(
        cooldown.batch_get(slice::from_ref(&first)),
        vec![Some(counter(1))]
    );
    clock.set(10.001_f64);
    assert_eq!(cooldown.batch_get(slice::from_ref(&first)), vec![None]);
}

fn default_local_ttl_is_six_hundred_seconds() {
    assert_eq!(DEFAULT_LOCAL_TTL_SECONDS.to_bits(), 600.0_f64.to_bits());
    let clock = TestClock::new();
    let first = key("a");
    let cooldown = tier(&clock, None, 10.0);
    seed(&cooldown, &first, counter(1));
    clock.set(600.0_f64);
    assert_eq!(
        cooldown.batch_get(slice::from_ref(&first)),
        vec![Some(counter(1))]
    );
    clock.set(600.001_f64);
    assert_eq!(cooldown.batch_get(slice::from_ref(&first)), vec![None]);
}

fn backfill_ttl_comes_from_the_tier() {
    let clock = TestClock::new();
    let first = key("a");
    let cooldown = tier(&clock, Some(5.0_f64), 10.0);
    seed(&cooldown, &first, counter(1));
    clock.set(5.0_f64);
    assert_eq!(
        cooldown.batch_get(slice::from_ref(&first)),
        vec![Some(counter(1))]
    );
    clock.set(5.001_f64);
    assert_eq!(cooldown.batch_get(slice::from_ref(&first)), vec![None]);
}

async fn empty_keys_never_arm_or_read() {
    let clock = TestClock::new();
    let tiers = tiers(tier(&clock, None, 10.0), None);
    let store = MemoryStore::healthy(values(&[("a", 1)]));
    let mut request = RequestReads::default();
    assert!(!RoutingPrefetch::arm(
        &read_keys(Vec::new(), None),
        &tiers,
        true,
        &mut request,
    ));
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let results = read_once(&mut batch, &store, &tiers, &mut request, &[]).await;
    assert!(results.cooldown.is_empty());
    assert!(results.usage.is_none());
    assert!(store.reads().is_empty());
}

async fn usage_without_keys_still_tracks_the_selector() {
    let clock = TestClock::new();
    let cooldown = key("cooldown");
    let tiers = tiers(tier(&clock, None, 10.0), Some(tier(&clock, None, 10.0)));
    let store = MemoryStore::healthy(values(&[("cooldown", 2)]));
    let mut request = RequestReads::default();
    assert!(RoutingPrefetch::arm(
        &read_keys(vec![cooldown.clone()], Some(usage(&[], &[]))),
        &tiers,
        true,
        &mut request,
    ));
    let mut batch = RoutingReadBatch::for_strategy(Some(usage(&[], &[])), true).unwrap();
    let results = read_once(
        &mut batch,
        &store,
        &tiers,
        &mut request,
        slice::from_ref(&cooldown),
    )
    .await;
    assert_eq!(results.usage, Some(Vec::new()));
    let prefetched = batch.prefetched_usage.as_ref().unwrap();
    assert!(prefetched.keys.is_empty());
    assert_eq!(prefetched.values_for(&[]), Some(Vec::new()));
}

async fn circuit_open_keeps_the_local_values() {
    let clock = TestClock::new();
    let first = key("a");
    let second = key("b");
    let cooldown = tier(&clock, None, 10.0);
    seed(&cooldown, &first, counter(1));
    let tiers = tiers(cooldown, None);
    let store = MemoryStore::new(values(&[("b", 2)]), Some(ReadWarning::CircuitOpen));
    let mut request = RequestReads::default();
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let results = read_once(
        &mut batch,
        &store,
        &tiers,
        &mut request,
        &[first, second.clone()],
    )
    .await;
    assert_eq!(results.cooldown, vec![Some(counter(1)), None]);
    assert_eq!(results.warning, Some(ReadWarning::CircuitOpen));
    assert_eq!(
        tiers
            .cooldown
            .prepare(slice::from_ref(&second))
            .reservation
            .due
            .len(),
        1
    );
}

async fn unavailable_keeps_the_reservation() {
    let clock = TestClock::new();
    let first = key("b");
    let tiers = tiers(tier(&clock, None, 10.0), None);
    let store = MemoryStore::new(values(&[("b", 2)]), Some(ReadWarning::Unavailable));
    let mut request = RequestReads::default();
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let results = read_once(
        &mut batch,
        &store,
        &tiers,
        &mut request,
        slice::from_ref(&first),
    )
    .await;
    assert_eq!(results.warning, Some(ReadWarning::Unavailable));
    assert!(
        tiers
            .cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .is_empty()
    );
}

async fn an_absent_remote_value_still_consumes_the_prefetch() {
    let clock = TestClock::new();
    let first = key("a");
    let second = key("b");
    let cooldown = tier(&clock, None, 10.0);
    seed(&cooldown, &first, counter(1));
    let tiers = tiers(cooldown, None);
    let store = MemoryStore::healthy(values(&[]));
    let mut request = RequestReads::default();
    assert!(RoutingPrefetch::arm(
        &read_keys(vec![first.clone(), second.clone()], None),
        &tiers,
        true,
        &mut request,
    ));
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let results = read_once(
        &mut batch,
        &store,
        &tiers,
        &mut request,
        &[first, second.clone()],
    )
    .await;
    assert_eq!(results.cooldown, vec![Some(counter(1)), None]);
    assert_eq!(store.reads(), vec![vec![second]]);
    assert!(request.prefetch.is_none());
}

async fn duplicate_cooldown_keys_are_read_once() {
    let clock = TestClock::new();
    let first = key("a");
    let tiers = tiers(tier(&clock, None, 10.0), None);
    let store = MemoryStore::healthy(values(&[("a", 2)]));
    let mut request = RequestReads::default();
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let cooldown_keys = [first.clone(), first.clone()];
    let results = read_once(&mut batch, &store, &tiers, &mut request, &cooldown_keys).await;
    assert_eq!(results.cooldown, vec![Some(counter(2)), Some(counter(2))]);
    assert_eq!(store.reads(), vec![vec![first]]);
}

fn local_entries_are_capped() {
    let clock = TestClock::new();
    let first = key("a");
    let second = key("b");
    let third = key("c");
    let cooldown = tier_capped(&clock, 2, 1_000);
    clock.set(0.0_f64);
    seed(&cooldown, &first, counter(0));
    clock.set(1.0_f64);
    seed(&cooldown, &second, counter(1));
    clock.set(2.0_f64);
    seed(&cooldown, &third, counter(2));
    assert_eq!(
        cooldown.batch_get(&[first, second, third]),
        vec![None, Some(counter(1)), Some(counter(2))]
    );
}

fn last_reads_are_capped() {
    let clock = TestClock::new();
    let reads = keys(&["a", "b", "c"]);
    let cooldown = tier_capped(&clock, 200, 2);
    let first = cooldown.prepare(&reads[..1]).reservation.due;
    clock.set(1.0_f64);
    let second = cooldown.prepare(&reads[1..2]).reservation.due;
    clock.set(2.0_f64);
    let third = cooldown.prepare(&reads[2..]).reservation.due;
    assert_eq!([first, second, third].concat(), reads);
    let state = cooldown.state.lock().unwrap();
    assert!(state.last_reads.keys().eq(&reads[1..]));
    drop(state);
}

async fn real_store_opens_the_circuit_and_releases() {
    let server = FakeRedis::try_start().await.unwrap();
    let breaker_clock = BreakerTestClock::new();
    let store = real_store(&server, 1, 60_000, &breaker_clock);
    server.set_down(true);
    let clock = TestClock::new();
    let tiers = tiers(tier(&clock, None, 10.0), None);
    let mut request = RequestReads::default();
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let warm_key = key("deployment:a:cooldown");
    let warm = read_once(
        &mut batch,
        &store,
        &tiers,
        &mut request,
        slice::from_ref(&warm_key),
    )
    .await;
    assert_eq!(warm.warning, Some(ReadWarning::Unavailable));
    let open_key = key("deployment:b:cooldown");
    let opened = read_once(
        &mut batch,
        &store,
        &tiers,
        &mut request,
        slice::from_ref(&open_key),
    )
    .await;
    assert_eq!(opened.warning, Some(ReadWarning::CircuitOpen));
    assert_eq!(
        tiers
            .cooldown
            .prepare(slice::from_ref(&open_key))
            .reservation
            .due
            .len(),
        1
    );
}

async fn real_store_keeps_the_reservation_when_unavailable() {
    let server = FakeRedis::try_start().await.unwrap();
    let breaker_clock = BreakerTestClock::new();
    let store = real_store(&server, 100, 60_000, &breaker_clock);
    server.set_down(true);
    let clock = TestClock::new();
    let tiers = tiers(tier(&clock, None, 10.0), None);
    let mut request = RequestReads::default();
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let first = key("deployment:a:cooldown");
    let results = read_once(
        &mut batch,
        &store,
        &tiers,
        &mut request,
        slice::from_ref(&first),
    )
    .await;
    assert_eq!(results.warning, Some(ReadWarning::Unavailable));
    assert!(
        tiers
            .cooldown
            .prepare(slice::from_ref(&first))
            .reservation
            .due
            .is_empty()
    );
}

async fn real_store_serves_a_recovered_probe() {
    let server = FakeRedis::try_start().await.unwrap();
    let breaker_clock = BreakerTestClock::new();
    let store = real_store(&server, 1, 100, &breaker_clock);
    server.set_down(true);
    let clock = TestClock::new();
    let tiers = tiers(tier(&clock, None, 10.0), None);
    let mut request = RequestReads::default();
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let warm_key = key("deployment:a:cooldown");
    let warm = read_once(
        &mut batch,
        &store,
        &tiers,
        &mut request,
        slice::from_ref(&warm_key),
    )
    .await;
    assert_eq!(warm.warning, Some(ReadWarning::Unavailable));
    breaker_clock.set_millis(200);
    server.set_down(false);
    let recovered = key("deployment:b:cooldown");
    seed_remote(&server, &recovered, &counter(7));
    let results = read_once(
        &mut batch,
        &store,
        &tiers,
        &mut request,
        slice::from_ref(&recovered),
    )
    .await;
    assert_eq!(results.cooldown, vec![Some(counter(7))]);
    assert!(results.warning.is_none());
    assert_eq!(
        tiers.cooldown.batch_get(slice::from_ref(&recovered)),
        vec![Some(counter(7))]
    );
}

fn apply_prefetched_requires_a_covered_key() {
    let clock = TestClock::new();
    let first = key("a");
    let second = key("b");
    let cooldown = tier(&clock, None, 10.0);
    seed(&cooldown, &first, counter(1));
    let fetched = vec![second.clone()];
    let values = BTreeMap::from([(second.clone(), counter(7))]);
    assert_eq!(
        apply_prefetched(&cooldown, &[first.clone(), second], &fetched, &values),
        Some(vec![Some(counter(1)), Some(counter(7))])
    );
    assert_eq!(
        apply_prefetched(&cooldown, &[first, key("c")], &fetched, &values),
        None
    );
}

#[test]
fn entry_promotion_order() {
    let clock = TestClock::new();
    let batch = keys(&["z", "b", "a"]);
    let fetched = values(&[("z", 1), ("b", 2), ("a", 3)]);
    let promoted = tier_capped(&clock, 2, DEFAULT_MAX_LAST_READS);
    assert_eq!(
        promoted.apply(&batch, &[None, None, None], &fetched),
        [Some(counter(1)), Some(counter(2)), Some(counter(3))]
    );
    let survivors = [None, Some(counter(2)), Some(counter(3))];
    assert_eq!(promoted.batch_get(&batch), survivors);
    let backfilled = tier_capped(&clock, 2, DEFAULT_MAX_LAST_READS);
    backfilled.backfill(&batch[..2], &fetched);
    assert_eq!(backfilled.batch_get(&batch[..1]), [Some(counter(1))]);
    backfilled.backfill(&batch[2..], &fetched);
    assert_eq!(backfilled.batch_get(&batch), survivors);
}

#[test]
fn reservation_order() {
    let clock = TestClock::new();
    let reads = tier_capped(&clock, DEFAULT_MAX_LOCAL_ENTRIES, 2);
    let held = keys(&["z", "b"]);
    assert_eq!(reads.prepare(&held).reservation.due, held);
    clock.set(5.0_f64);
    let batch = keys(&["a", "z", "b"]);
    assert_eq!(reads.prepare(&batch).reservation.due, batch);
    assert!(reads.state.lock().unwrap().last_reads.keys().eq(&held));
}

#[test]
fn reservation_renewal() {
    let clock = TestClock::new();
    let reads = tier_capped(&clock, DEFAULT_MAX_LOCAL_ENTRIES, 3);
    let [first, second, third] = [key("z"), key("b"), key("a")];
    let held = reads.prepare(slice::from_ref(&first)).reservation.due;
    assert_eq!(held.as_slice(), slice::from_ref(&first));
    clock.set(1.0_f64);
    let next = reads.prepare(slice::from_ref(&second)).reservation.due;
    assert_eq!(next.as_slice(), slice::from_ref(&second));
    clock.set(10.0_f64);
    let due_again = [first.clone(), third.clone()];
    assert_eq!(reads.prepare(&due_again).reservation.due, due_again);
    clock.set(11.0_f64);
    let renewal = reads.prepare(slice::from_ref(&second));
    assert_eq!(renewal.reservation.due.as_slice(), slice::from_ref(&second));
    let dropped = [second.clone(), third.clone()];
    assert!(reads.state.lock().unwrap().last_reads.keys().eq(&dropped));
    let refill = reads.prepare(slice::from_ref(&first)).reservation.due;
    assert_eq!(refill.as_slice(), slice::from_ref(&first));
    reads.release(&renewal.reservation);
    let state = reads.state.lock().unwrap();
    assert!(state.last_reads.keys().eq(&[third, first, second.clone()]));
    assert_eq!(state.last_reads.get(&second), Some(&1.0_f64));
    drop(state);
}

#[test]
fn earliest_resident_expires() {
    let clock = TestClock::new();
    let mut memory = tier_capped(&clock, 2, DEFAULT_MAX_LAST_READS);
    memory.settings.backfill_ttl_seconds = 40.0_f64;
    seed(&memory, &key("late"), counter(1));
    memory.settings.backfill_ttl_seconds = 14.0_f64;
    seed(&memory, &key("early"), counter(2));
    clock.set(3.0_f64);
    memory.settings.backfill_ttl_seconds = 4.0_f64;
    seed(&memory, &key("new"), counter(3));
    assert_eq!(
        memory.batch_get(&keys(&["late", "early", "new"])),
        [Some(counter(1)), None, Some(counter(3))]
    );
}

#[test]
fn write_prunes_at_the_exact_deadline() {
    let clock = TestClock::new();
    let memory = tier(&clock, Some(10.0_f64), 10.0);
    let expiring = key("a");
    seed(&memory, &expiring, counter(1));
    clock.set(10.0_f64);
    let readable = memory.batch_get(slice::from_ref(&expiring));
    assert_eq!(readable, [Some(counter(1))]);
    seed(&memory, &key("b"), counter(2));
    assert_eq!(
        memory.batch_get(&keys(&["a", "b"])),
        [None, Some(counter(2))]
    );
}

#[test]
fn zero_capacities_keep_nothing() {
    let clock = TestClock::new();
    let memory = tier_capped(&clock, 0, 0);
    let missing = key("a");
    seed(&memory, &missing, counter(1));
    assert_eq!(memory.batch_get(slice::from_ref(&missing)), [None]);
    let first = memory.prepare(slice::from_ref(&missing)).reservation.due;
    assert_eq!(first.as_slice(), slice::from_ref(&missing));
    let second = memory.prepare(slice::from_ref(&missing)).reservation.due;
    assert_eq!(second.as_slice(), slice::from_ref(&missing));
    assert!(memory.state.lock().unwrap().last_reads.is_empty());
}

#[test]
fn health_write_replaces_its_entry() {
    let mut state = TierState::<HealthSnapshot>::default();
    let snapshot = key("health");
    let first = LocalEntry {
        value: HealthSnapshot::new(),
        expires_at: 15.0_f64,
    };
    state.entries.insert(snapshot.clone(), first);
    let second = LocalEntry {
        value: HealthSnapshot::new(),
        expires_at: 30.0_f64,
    };
    state.entries.insert(snapshot.clone(), second);
    assert_eq!(state.entries.ordered.len(), 1);
    let kept = state.entries.get(&snapshot).map(|entry| entry.expires_at);
    assert_eq!(kept, Some(30.0_f64));
}

fn record_at(timestamp: f64, cooldown_time: f64) -> CooldownRecord {
    CooldownRecord {
        exception_received: String::new(),
        status_code: "429".to_owned(),
        timestamp,
        cooldown_time,
    }
}

fn cooldown_tier(clock: &TestClock) -> LocalTier<CooldownRecord> {
    clock.set(3.0_f64);
    LocalTier {
        settings: ReadTierSettings {
            backfill_ttl_seconds: DEFAULT_LOCAL_TTL_SECONDS,
            read_expiry_seconds: 1.0_f64,
            max_entries: DEFAULT_MAX_LOCAL_ENTRIES,
            max_last_reads: DEFAULT_MAX_LAST_READS,
        },
        clock: clock.handle(),
        state: Mutex::new(TierState::default()),
    }
}

fn catalog_ids(count: u16) -> Vec<RouteKey> {
    (0..count).map(|index| key(&format!("z{index}"))).collect()
}

// 200 cooldowns promoted at second 3 and corrected as active_from_results does: z0 ends at 11, the rest at 37
fn promoted(clock: &TestClock) -> LocalTier<CooldownRecord> {
    let memory = cooldown_tier(clock);
    let ids = catalog_ids(200);
    let fetched: BTreeMap<_, _> = ids
        .iter()
        .map(|id| {
            let seconds = if id.as_ref() == "z0" {
                11.0_f64
            } else {
                37.0_f64
            };
            (id.clone(), record_at(0.0_f64, seconds))
        })
        .collect();
    let merged = memory.apply(&ids, &vec![None; ids.len()], &fetched);
    assert_eq!(merged.len(), 200);
    let mut state = memory.state.lock().unwrap();
    for (id, record) in fetched {
        let expires_at = record.cooldown_time;
        let corrected = LocalEntry {
            value: record,
            expires_at,
        };
        state.entries.insert(id, corrected);
    }
    drop(state);
    memory
}

#[test]
fn write_during_shared_miss() {
    let clock = TestClock::new();
    let memory = promoted(&clock);
    let missing = key("a");
    let requested = slice::from_ref(&missing);
    let pending = memory.prepare(requested);
    assert_eq!(pending.reservation.due.as_slice(), requested);
    memory.store(&missing, &record_at(3.0_f64, 20.0_f64), 20.0_f64, 3.0_f64);
    let merged = memory.apply(requested, &pending.local, &BTreeMap::new());
    assert_eq!(merged, [None]);
    let state = memory.state.lock().unwrap();
    assert!(state.entries.get(&key("z0")).is_none());
    let written = state.entries.get(&missing).map(|entry| entry.expires_at);
    assert_eq!(written, Some(23.0_f64));
    assert_eq!(state.entries.ordered.len(), 200);
    drop(state);
}

#[test]
fn overwrite_at_capacity() {
    let clock = TestClock::new();
    let memory = promoted(&clock);
    let missing = key("a");
    let pending = memory.prepare(slice::from_ref(&missing));
    memory.store(&missing, &record_at(3.0_f64, 4.0_f64), 4.0_f64, 3.0_f64);
    assert!(
        memory
            .state
            .lock()
            .unwrap()
            .entries
            .get(&key("z0"))
            .is_none()
    );
    memory.store(&key("z1"), &record_at(3.0_f64, 41.0_f64), 41.0_f64, 3.0_f64);
    let merged = memory.apply(slice::from_ref(&missing), &pending.local, &BTreeMap::new());
    assert_eq!(merged, [None]);
    let state = memory.state.lock().unwrap();
    assert!(state.entries.get(&missing).is_none());
    let resident = state.entries.get(&key("z1")).unwrap();
    assert_eq!(resident.value, record_at(3.0_f64, 41.0_f64));
    assert_eq!(resident.expires_at.to_bits(), 37.0_f64.to_bits());
    assert_eq!(state.entries.ordered.len(), 199);
    drop(state);
}

#[test]
fn evicted_overwrite_starts_fresh() {
    let clock = TestClock::new();
    let memory = promoted(&clock);
    memory.store(&key("z0"), &record_at(3.0_f64, 41.0_f64), 41.0_f64, 3.0_f64);
    let state = memory.state.lock().unwrap();
    let rewritten = state.entries.get(&key("z0")).unwrap();
    assert_eq!(rewritten.value, record_at(3.0_f64, 41.0_f64));
    assert_eq!(rewritten.expires_at.to_bits(), 44.0_f64.to_bits());
    assert_eq!(state.entries.ordered.len(), 200);
    drop(state);
}

#[rstest]
#[case::second_key("z1", 2.0_f64, None)]
#[case::penultimate_key("z199", 4.0_f64, Some(603.0_f64))]
fn catalog_reply_after_local_write(
    #[case] raw: &str,
    #[case] seconds: f64,
    #[case] expiry: Option<f64>,
) {
    let clock = TestClock::new();
    let memory = cooldown_tier(&clock);
    let ids = catalog_ids(201);
    let pending = memory.prepare(&ids);
    memory.store(&key(raw), &record_at(3.0_f64, seconds), seconds, 3.0_f64);
    let fetched: BTreeMap<_, _> = ids
        .iter()
        .map(|id| (id.clone(), record_at(0.0_f64, 37.0_f64)))
        .collect();
    let scope = Context::current_with_value(BackfillLimit(DEFAULT_MAX_LOCAL_ENTRIES)).attach();
    let merged = memory.apply(&ids, &pending.local, &fetched);
    drop(scope);
    assert_eq!(merged.len(), 201);
    let state = memory.state.lock().unwrap();
    let kept = state.entries.get(&key(raw)).map(|entry| entry.expires_at);
    assert_eq!(kept, expiry);
    assert_eq!(state.entries.ordered.len(), 200);
    drop(state);
}

#[test]
fn backfill_reads_hits_before_writing() {
    let clock = TestClock::new();
    let mut memory = tier_capped(&clock, 2, DEFAULT_MAX_LAST_READS);
    memory.settings.backfill_ttl_seconds = 10.0_f64;
    seed(&memory, &key("b"), counter(1));
    memory.settings.backfill_ttl_seconds = 20.0_f64;
    seed(&memory, &key("x"), counter(2));
    memory.settings.backfill_ttl_seconds = DEFAULT_LOCAL_TTL_SECONDS;
    let fetched = values(&[("a", 3), ("b", 4), ("c", 5)]);
    memory.backfill(&keys(&["a", "b", "c"]), &fetched);
    assert_eq!(
        memory.batch_get(&keys(&["a", "b", "c", "x"])),
        [Some(counter(3)), None, Some(counter(5)), None]
    );
}

#[test]
fn backfill_keeps_a_hit_until_its_deadline() {
    let clock = TestClock::new();
    let memory = tier(&clock, Some(10.0_f64), 10.0);
    let resident = key("a");
    seed(&memory, &resident, counter(1));
    clock.set(10.0_f64);
    memory.backfill(slice::from_ref(&resident), &values(&[("a", 2)]));
    let kept = memory.batch_get(slice::from_ref(&resident));
    assert_eq!(kept, [Some(counter(1))]);
    clock.set(11.0_f64);
    memory.backfill(slice::from_ref(&resident), &BTreeMap::new());
    clock.set(9.0_f64);
    assert_eq!(memory.batch_get(slice::from_ref(&resident)), [None]);
}

#[test]
fn release_restores_in_reservation_order() {
    let clock = TestClock::new();
    let reads = tier_capped(&clock, DEFAULT_MAX_LOCAL_ENTRIES, 2);
    let held = keys(&["z", "a"]);
    assert_eq!(reads.prepare(&held[..1]).reservation.due.len(), 1);
    clock.set(1.0_f64);
    assert_eq!(reads.prepare(&held[1..]).reservation.due.len(), 1);
    clock.set(11.0_f64);
    let renewal = reads.prepare(&held);
    assert_eq!(renewal.reservation.due, held);
    reads.release(&renewal.reservation);
    let state = reads.state.lock().unwrap();
    let restored: Vec<_> = state.last_reads.iter().collect();
    assert_eq!(restored, [(&held[0], &0.0_f64), (&held[1], &1.0_f64)]);
    drop(state);
}

#[tokio::test]
async fn promotion_follows_due_order() {
    let clock = TestClock::new();
    let tiers = tiers(tier_capped(&clock, 1, 2), None);
    let held = keys(&["z", "b"]);
    assert_eq!(tiers.cooldown.prepare(&held).reservation.due, held);
    clock.set(5.0_f64);
    let store = MemoryStore::healthy(values(&[("z", 1), ("a", 2)]));
    let mut request = RequestReads::default();
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let requested = keys(&["z", "a", "z"]);
    let results = read_once(&mut batch, &store, &tiers, &mut request, &requested).await;
    let merged = [Some(counter(1)), Some(counter(2)), Some(counter(1))];
    assert_eq!(results.cooldown, merged);
    assert_eq!(store.reads(), [keys(&["a", "z"])]);
    let survivors = tiers.cooldown.batch_get(&requested[..2]);
    assert_eq!(survivors, [Some(counter(1)), None]);
}

#[test]
fn prefetched_promotion_follows_request_order() {
    let clock = TestClock::new();
    let memory = tier_capped(&clock, 1, DEFAULT_MAX_LAST_READS);
    let requested = keys(&["z", "a"]);
    let fetched = keys(&["a", "z"]);
    let remote = values(&[("z", 1), ("a", 2)]);
    let merged = apply_prefetched(&memory, &requested, &fetched, &remote);
    assert_eq!(merged, Some(vec![Some(counter(1)), Some(counter(2))]));
    assert_eq!(memory.batch_get(&requested), [None, Some(counter(2))]);
}

#[tokio::test]
async fn repeated_due_keys_promote_once() {
    let clock = TestClock::new();
    let requested = keys(&["z", "a", "z"]);
    let remote = values(&[("z", 1), ("a", 2)]);
    let tiers = tiers(tier_capped(&clock, 1, 1), None);
    let store = MemoryStore::healthy(remote.clone());
    let mut request = RequestReads::default();
    let mut batch = RoutingReadBatch::for_strategy(None, true).unwrap();
    let results = read_once(&mut batch, &store, &tiers, &mut request, &requested).await;
    let merged = [Some(counter(1)), Some(counter(2)), Some(counter(1))];
    assert_eq!(results.cooldown, merged);
    let resident = [None, Some(counter(2))];
    assert_eq!(tiers.cooldown.batch_get(&requested[..2]), resident);
    let backfilled = tier_capped(&clock, 1, 1);
    let due = backfilled.prepare(&requested).reservation.due;
    assert_eq!(due, requested);
    backfilled.backfill(&due, &remote);
    assert_eq!(backfilled.batch_get(&requested[..2]), resident);
}

#[tokio::test]
async fn configured_reservation_capacity_spans_requests() {
    let clock = TestClock::new();
    let (server, cache) = configured_cooldowns("2", &clock).await;
    assert_eq!(cooldown_read(&cache, &clock, 0.0_f64, &["a"]).await, [None]);
    assert_eq!(cooldown_read(&cache, &clock, 1.0_f64, &["b"]).await, [None]);
    assert_eq!(cooldown_read(&cache, &clock, 2.0_f64, &["c"]).await, [None]);
    let record = record_at(0.0_f64, 30.0_f64);
    let stored = serde_json::to_vec(&record).unwrap();
    server.seed(&format!("{KEY_PREFIX}a{KEY_SUFFIX}"), &stored, -1);
    server.seed(&format!("{KEY_PREFIX}b{KEY_SUFFIX}"), &stored, -1);
    let reread = cooldown_read(&cache, &clock, 3.0_f64, &["b", "a"]).await;
    assert_eq!(reread, [None, Some(record)]);
}

#[tokio::test]
async fn zero_reservation_capacity_reads_every_miss() {
    let clock = TestClock::new();
    let (server, cache) = configured_cooldowns("0", &clock).await;
    assert_eq!(cooldown_read(&cache, &clock, 0.0_f64, &["a"]).await, [None]);
    let record = record_at(0.0_f64, 30.0_f64);
    let stored = serde_json::to_vec(&record).unwrap();
    server.seed(&format!("{KEY_PREFIX}a{KEY_SUFFIX}"), &stored, -1);
    let reread = cooldown_read(&cache, &clock, 1.0_f64, &["a"]).await;
    assert_eq!(reread, [Some(record)]);
}

// every request lands inside the ten-second read interval, so only the reservation capacity decides whether Redis is read again
async fn configured_cooldowns(size: &str, clock: &TestClock) -> (FakeRedis, CooldownCache) {
    let capacity = ("DEFAULT_MAX_REDIS_BATCH_CACHE_SIZE", size);
    let interval = ("DEFAULT_COOLDOWN_REDIS_READ_INTERVAL_SECONDS", "10");
    let lookup = BTreeMap::from(
        [capacity, interval].map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    let settings = cooldown_settings(&config.sections.cooldown_state, 5.0_f64);
    let server = FakeRedis::try_start().await.unwrap();
    let store = real_store(&server, 100, 60_000, &BreakerTestClock::new());
    let shared = Arc::new(StoreCooldowns {
        store: Some(Arc::new(store)),
    });
    let cache = CooldownCache::new(&settings, shared, clock.handle());
    (server, cache)
}

// a fresh batch and request per call, so only the tier's reservations carry over between reads
async fn cooldown_read(
    cache: &CooldownCache,
    clock: &TestClock,
    at: f64,
    model_ids: &[&str],
) -> Vec<Option<CooldownRecord>> {
    clock.set(at);
    let mut batch = RoutingReadBatch::default();
    let mut request = RequestReads::default();
    let requested: Vec<String> = model_ids.iter().map(|id| (*id).to_owned()).collect();
    cache
        .read(&mut batch, &mut request, &requested)
        .await
        .unwrap()
}

#[rstest]
#[case::no_entries(0)]
#[case::two_entries(2)]
fn local_cooldown_writes_use_the_capacity(#[case] capacity: usize) {
    let clock = TestClock::new();
    let mut memory = cooldown_tier(&clock);
    memory.settings.max_entries = capacity;
    let missing = key("a");
    let pending = memory.prepare(slice::from_ref(&missing));
    for raw in ["a", "b", "c"] {
        memory.store(&key(raw), &record_at(3.0_f64, 20.0_f64), 20.0_f64, 3.0_f64);
    }
    let merged = memory.apply(slice::from_ref(&missing), &pending.local, &BTreeMap::new());
    assert_eq!(merged, [None]);
    assert_eq!(memory.state.lock().unwrap().entries.ordered.len(), capacity);
}
