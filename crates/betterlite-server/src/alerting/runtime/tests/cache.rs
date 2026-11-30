use std::sync::Arc;
use std::time::Duration;

use betterlite_logging::alert_settings::records::HangingRequestData;
use betterlite_logging::hanging_requests::cache::{HangingCacheFactory as _, HangingRequestCache};

use super::support::FakeClock;
use crate::alerting::runtime::hanging::RuntimeHangingCacheFactory;

fn request(request_id: &str, created_at: f64) -> HangingRequestData {
    HangingRequestData::new(request_id.to_owned(), "gpt-4o".to_owned(), created_at)
}

fn new_cache(clock: &FakeClock) -> Arc<dyn HangingRequestCache> {
    RuntimeHangingCacheFactory {
        clock: clock.handle(),
    }
    .create(Duration::ZERO)
}

// each insert gets a later expiry, so request-0 is the earliest when the store fills
async fn insert_two_hundred_and_one(clock: &FakeClock, cache: &dyn HangingRequestCache) {
    for index in 0_u32..201_u32 {
        clock.advance(1.0);
        let key = format!("request-{index}");
        cache
            .insert(&key, &request(&key, 1_000.0), Duration::from_secs(300))
            .await;
    }
}

#[tokio::test]
async fn an_inserted_entry_is_readable_back() {
    let clock = FakeClock::at(1_000.0);
    let cache = new_cache(&clock);
    cache
        .insert(
            "request-1",
            &request("request-1", 1_000.0),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        cache.get("request-1").await,
        Some(request("request-1", 1_000.0))
    );
}

#[tokio::test]
async fn an_entry_past_its_expiry_is_dropped() {
    let clock = FakeClock::at(1_000.0);
    let cache = new_cache(&clock);
    cache
        .insert(
            "request-1",
            &request("request-1", 1_000.0),
            Duration::from_secs(5),
        )
        .await;
    clock.advance(10.0);
    assert_eq!(cache.get("request-1").await, None);
}

#[tokio::test]
async fn an_entry_stays_live_at_its_expiry_instant() {
    let clock = FakeClock::at(1_000.0);
    let cache = new_cache(&clock);
    cache
        .insert(
            "request-1",
            &request("request-1", 1_000.0),
            Duration::from_secs(5),
        )
        .await;
    clock.advance(5.0);
    assert_eq!(
        cache.get("request-1").await,
        Some(request("request-1", 1_000.0))
    );
    clock.advance(0.5);
    assert_eq!(cache.get("request-1").await, None);
}

#[tokio::test]
async fn the_hanging_cache_holds_at_most_two_hundred_entries() {
    let clock = FakeClock::at(1_000.0);
    let cache = new_cache(&clock);
    insert_two_hundred_and_one(&clock, cache.as_ref()).await;
    assert_eq!(cache.get("request-0").await, None);
    assert!(cache.get("request-1").await.is_some());
    assert_eq!(cache.oldest_keys(1_000).await.len(), 200);
}

#[tokio::test]
async fn the_earliest_expiry_sorts_first_and_the_limit_applies() {
    let clock = FakeClock::at(1_000.0);
    let cache = new_cache(&clock);
    cache
        .insert("late", &request("late", 1_000.0), Duration::from_secs(20))
        .await;
    cache
        .insert("early", &request("early", 1_000.0), Duration::from_secs(10))
        .await;
    assert_eq!(cache.oldest_keys(1).await, vec!["early".to_owned()]);
    assert_eq!(
        cache.oldest_keys(10).await,
        vec!["early".to_owned(), "late".to_owned()]
    );
}

#[tokio::test]
async fn a_removed_entry_is_gone() {
    let clock = FakeClock::at(1_000.0);
    let cache = new_cache(&clock);
    cache
        .insert(
            "request-1",
            &request("request-1", 1_000.0),
            Duration::from_secs(30),
        )
        .await;
    cache.remove("request-1");
    assert_eq!(cache.get("request-1").await, None);
    assert!(cache.oldest_keys(10).await.is_empty());
}

#[tokio::test]
async fn a_replacement_keeps_the_entry_and_changes_its_data() {
    let clock = FakeClock::at(1_000.0);
    let cache = new_cache(&clock);
    cache
        .insert(
            "request-1",
            &request("request-1", 1_000.0),
            Duration::from_secs(30),
        )
        .await;
    let mut updated = request("request-1", 1_000.0);
    updated.alerted = true;
    cache.replace("request-1", &updated).await;
    assert_eq!(cache.get("request-1").await, Some(updated));
}
