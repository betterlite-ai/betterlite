#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::budget_counter::{BudgetCounter, CounterEntityType};
use betterlite_auth::reservation_admission::engine::AdmissionRequest;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_redis_fixture::server::RedisFixture;
use redis::aio::MultiplexedConnection;
use rust_decimal::Decimal;

use super::ReservationBackend;
use crate::budget_services::tests::support::{cache, counter, redis_cache, seed_spend, services};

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

const fn admission(counters: &[BudgetCounter]) -> AdmissionRequest<'_> {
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

// the MGET count Redis reports, so a test sees whether the batch served the reads
async fn mget_calls(connection: &mut MultiplexedConnection) -> u64 {
    let stats: String = redis::cmd("INFO")
        .arg("commandstats")
        .query_async(connection)
        .await
        .expect("the command stats read");
    stats
        .lines()
        .find_map(|line| line.strip_prefix("cmdstat_mget:calls="))
        .and_then(|rest| rest.split(',').next())
        .and_then(|calls| calls.parse().ok())
        .unwrap_or_default()
}

#[tokio::test]
async fn admit_charges_the_counters_through_the_engine() {
    let spend_cache = cache();
    seed_spend(&spend_cache, KEY_COUNTER, 1.5_f64);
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
    seed_spend(&spend_cache, KEY_COUNTER, 1.5_f64);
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
    let before = mget_calls(&mut connection).await;
    let request = reservations(&spend_cache).open();
    let charged = counters();
    let keys = BTreeSet::from([KEY_COUNTER.to_owned(), USER_COUNTER.to_owned()]);
    let scope = request.enter_scope(&keys);
    let mut applied = Vec::new();
    request
        .admit(&admission(&charged), &mut applied)
        .await
        .expect("the admission");
    drop(scope);
    let after = mget_calls(&mut connection).await;
    assert_eq!((before, after), (0_u64, 1_u64));
    assert_eq!(request.redis_default_ttl(), Some(60_i64));
}
