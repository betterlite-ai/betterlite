#![cfg(test)]

use std::collections::BTreeSet;
use std::error::Error as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader as _};
use betterlite_auth::budget_counter::{BudgetCounter, CounterEntityType};
use betterlite_auth::current_spend::{SpendQuery, WindowDescriptors};
use betterlite_auth::reservation_admission::engine::AdmissionRequest;
use betterlite_auth::spend_reseed::cache::ReseedCache as _;
use betterlite_auth::spend_reseed::cache::dual::ReseedCacheError;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_redis::redis_cache_admin::info_parse::{InfoValue, parse_info};
use betterlite_redis_fixture::server::RedisFixture;
use redis::aio::MultiplexedConnection;
use rstest::rstest;
use rust_decimal::Decimal;

use super::ReservationBackend;
use super::validation::ValidationSpend;
use crate::budget_services::production::counter_cache;
use crate::budget_services::settlement_ports;
use crate::budget_services::tests::support::{
    cache, counter, redis_cache, redis_number, services, settlement_parts,
};

const KEY_COUNTER: &str = "spend:key:reservation-ports";
const USER_COUNTER: &str = "spend:user:reservation-ports";

// a counter with nothing to seed, so admission reads its spend and charges it
fn budget_counter(counter_key: &str, entity_type: CounterEntityType) -> BudgetCounter {
    BudgetCounter {
        counter_key: counter_key.to_owned(),
        max_budget: Decimal::from(100_i32),
        fallback_spend: Decimal::ZERO,
        entity_type,
        entity_id: "reservation-ports".to_owned(),
        source_cache_key: None,
        spend_log_entity_id: None,
        window_duration: None,
        window_start: None,
    }
}

fn counters() -> [BudgetCounter; 2] {
    [
        budget_counter(KEY_COUNTER, CounterEntityType::Key),
        budget_counter(USER_COUNTER, CounterEntityType::User),
    ]
}

fn admission(counters: &[BudgetCounter]) -> AdmissionRequest<'_> {
    AdmissionRequest {
        counters,
        token: None,
        reservation_cost: Decimal::new(25, 1),
        fail_closed_budget_enforcement: false,
        budget_exceeded_status: 422,
        throttle_percentage: None,
    }
}

fn reservations(spend_cache: &Arc<DualCache<LocalMemoryOps>>) -> Arc<dyn ReservationBackend> {
    services(spend_cache, true)
        .reservations()
        .expect("the settlement backend reserves")
}

async fn connection(fixture: &RedisFixture) -> MultiplexedConnection {
    let url: &str = fixture.as_ref();
    redis::Client::open(url)
        .expect("the fixture url opens")
        .get_multiplexed_async_connection()
        .await
        .expect("the fixture connects")
}

// A batch should replace every individual GET, including the reads that initialize cold counters.
async fn redis_reads(connection: &mut MultiplexedConnection) -> (i64, i64) {
    let stats: String = redis::cmd("INFO")
        .arg("commandstats")
        .query_async(connection)
        .await
        .expect("the command stats read");
    let info = parse_info(&stats);
    let calls = |command: &str| {
        let Some(value) = info.get(command) else {
            return 0_i64;
        };
        let InfoValue::Map(fields) = value else {
            panic!("expected command statistics for {command}");
        };
        let Some(InfoValue::Int(count)) = fields.get("calls") else {
            panic!("expected an integer call count for {command}");
        };
        *count
    };
    (calls("cmdstat_mget"), calls("cmdstat_get"))
}

fn assert_clock_failure(error: &SpendReadError) {
    assert!(matches!(error, SpendReadError::Cache(_)));
    assert_eq!(error.to_string(), "the cache operation failed");
    let cause = error.source().expect("the original spend cache failure");
    assert!(matches!(
        cause.downcast_ref::<ReseedCacheError>(),
        Some(ReseedCacheError::Memory(BackendError::Cache {
            source: CacheError::InvalidClock
        }))
    ));
}

#[rstest]
#[case::direct(false)]
#[case::reseed(true)]
#[tokio::test]
async fn validation_counters_keep_the_cache_failure(#[case] reseed: bool) {
    let allow_read = Arc::new(AtomicBool::new(true));
    let clock = Arc::clone(&allow_read);
    let spend_cache = counter_cache(Arc::new(move || {
        if clock.swap(false, Ordering::Relaxed) {
            0.0_f64
        } else {
            f64::NAN
        }
    }))
    .unwrap();
    let budget = services(&spend_cache, true);
    // After the startup probe, allow one cache miss only when testing the reseed read.
    allow_read.store(reseed, Ordering::Relaxed);
    let reader = ValidationSpend {
        budget: &budget,
        fail_closed: true,
    };
    let query = SpendQuery {
        counter_key: KEY_COUNTER,
        fallback_spend: Decimal::ZERO,
        max_budget: Some(Decimal::TEN),
        window: WindowDescriptors {
            entity_type: None,
            entity_id: None,
            duration: None,
            start: None,
        },
        fallback_authoritative: false,
    };
    let error = reader.read_spend(&query).await.unwrap_err();
    assert_clock_failure(&error);
}

#[rstest]
#[case::cache_only(false)]
#[case::with_settlement(true)]
#[tokio::test]
async fn job_spend_read_reports_the_backend_failure(#[case] with_settlement: bool) {
    let spend_cache = counter_cache(Arc::new(|| f64::NAN)).unwrap();
    let ports = settlement_ports(spend_cache, with_settlement.then(settlement_parts), false);
    let reader = ports.spend.unwrap().reader;
    let error = reader
        .read_spend(KEY_COUNTER, Decimal::ZERO, Decimal::TEN)
        .await
        .unwrap_err();
    assert_clock_failure(&error);
}

#[tokio::test]
async fn admit_charges_the_counters_through_the_engine() {
    let spend_cache = cache();
    spend_cache
        .memory_set(KEY_COUNTER, Decimal::new(15, 1))
        .await
        .unwrap();
    let request = reservations(&spend_cache).open();
    let charged = counters();
    let mut applied = Vec::new();
    let admitted = request
        .admit(&admission(&charged), &mut applied)
        .await
        .expect("the admission");
    assert_eq!(admitted.reserved_cost, Decimal::new(25, 1));
    assert_eq!(applied.len(), 2);
    assert_eq!(
        counter(&spend_cache, KEY_COUNTER).await,
        Some(Decimal::from(4_i32))
    );
    assert_eq!(
        counter(&spend_cache, USER_COUNTER).await,
        Some(Decimal::new(25, 1))
    );
}

#[tokio::test]
async fn release_entries_returns_what_admit_applied() {
    let spend_cache = cache();
    spend_cache
        .memory_set(KEY_COUNTER, Decimal::new(15, 1))
        .await
        .unwrap();
    let request = reservations(&spend_cache).open();
    let charged = counters();
    let mut applied = Vec::new();
    request
        .admit(&admission(&charged), &mut applied)
        .await
        .expect("the admission");
    request
        .release_entries(&mut applied, Decimal::new(25, 1))
        .await;
    assert_eq!(
        counter(&spend_cache, KEY_COUNTER).await,
        Some(Decimal::new(15, 1))
    );
    assert_eq!(
        counter(&spend_cache, USER_COUNTER).await,
        Some(Decimal::ZERO)
    );
}

#[tokio::test]
async fn refresh_extends_the_redis_counter_ttl() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let spend_cache = cache();
    spend_cache.attach_redis_cache(Some(redis_cache(&fixture).await), None);
    let mut connection = connection(&fixture).await;
    let stored: String = redis::cmd("SET")
        .arg(KEY_COUNTER)
        .arg("1")
        .arg("EX")
        .arg(5_i64)
        .query_async(&mut connection)
        .await
        .expect("the counter is written");
    assert_eq!(stored, "OK");
    reservations(&spend_cache).refresh(KEY_COUNTER).await;
    let ttl: i64 = redis::cmd("TTL")
        .arg(KEY_COUNTER)
        .query_async(&mut connection)
        .await
        .expect("the TTL reads");
    assert!((55_i64..=60_i64).contains(&ttl), "{ttl}");
}

#[tokio::test]
async fn admit_reads_through_the_batch_enter_scope_opened() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let spend_cache = cache();
    spend_cache.attach_redis_cache(Some(redis_cache(&fixture).await), None);
    let mut connection = connection(&fixture).await;
    let before = redis_reads(&mut connection).await;
    let request = reservations(&spend_cache).open();
    let [mut key, mut user] = counters();
    key.source_cache_key = Some("reservation-ports".to_owned());
    user.source_cache_key = Some("owner".to_owned());
    let keys = BTreeSet::from([KEY_COUNTER.to_owned(), USER_COUNTER.to_owned()]);
    let scope = request.enter_scope(&keys);
    let mut applied = Vec::new();
    request
        .admit(&admission(&[key, user]), &mut applied)
        .await
        .expect("the admission");
    drop(scope);
    let after = redis_reads(&mut connection).await;
    assert_eq!(before, (0, 0));
    assert_eq!(after, (1, 0));
    assert_eq!(request.redis_default_ttl(), Some(60_i64));
}

#[tokio::test]
async fn redis_resize_sees_both_charges_in_the_open_batch() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let spend_cache = cache();
    let redis = redis_cache(&fixture).await;
    spend_cache.attach_redis_cache(Some(Arc::clone(&redis)), None);
    let request = reservations(&spend_cache).open();
    let [key, mut user] = counters();
    let limit = Decimal::new(125, 2);
    user.max_budget = limit;
    let keys = BTreeSet::from([KEY_COUNTER.to_owned(), USER_COUNTER.to_owned()]);
    let scope = request.enter_scope(&keys);
    let mut applied = Vec::new();
    let admitted = request
        .admit(&admission(&[key, user]), &mut applied)
        .await
        .expect("the second budget resizes both entries despite the initial Redis misses");
    drop(scope);
    assert_eq!(admitted.reserved_cost, limit);
    assert_eq!(applied.len(), 2);
    assert!(
        applied
            .iter()
            .all(|entry| entry.reserved_cost == Some(limit))
    );
    assert_eq!(redis_number(&redis, KEY_COUNTER).await, Some(limit));
    assert_eq!(redis_number(&redis, USER_COUNTER).await, Some(limit));
}
