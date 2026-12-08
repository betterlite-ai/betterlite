#![cfg(test)]
use super::DiscoveryCache;
use crate::mcp::upstream_discovery::{DiscoveryError, key::DiscoveryKey};
use betterlite_mcp::discovery_slots::clock::TokioClock;
use futures_util::{future::join_all, poll};
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::advance;

fn cache(ttl: Duration) -> DiscoveryCache<Vec<String>> {
    DiscoveryCache::new(ttl, Arc::new(TokioClock)).unwrap()
}
fn key(server: &str) -> DiscoveryKey {
    DiscoveryKey(server.to_owned(), None)
}
#[tokio::test(start_paused = true)]
async fn shares_copies_and_expires() {
    let cache = cache(Duration::from_secs(60));
    let (sender, receiver) = oneshot::channel();
    let mut first = Box::pin(cache.get(key("s"), async move { Ok(vec![receiver.await.unwrap()]) }));
    assert!(poll!(&mut first).is_pending());
    let mut second = Box::pin(cache.get(key("s"), async { Ok(vec!["wrong".to_owned()]) }));
    assert!(poll!(&mut second).is_pending());
    sender.send("original".to_owned()).unwrap();
    let mut answer = first.await.unwrap();
    answer.push("mutation".to_owned());
    assert_eq!(answer, ["original", "mutation"]);
    assert_eq!(second.await.unwrap(), ["original"]);
    advance(Duration::from_secs(60)).await;
    assert_eq!(
        cache.get(key("s"), async { Ok(Vec::new()) }).await.unwrap(),
        ["original"]
    );
    advance(Duration::from_nanos(1)).await;
    assert_eq!(
        cache
            .get(key("s"), async { Ok(vec!["new".to_owned()]) })
            .await
            .unwrap(),
        ["new"]
    );
}
#[tokio::test]
async fn invalidation_rejects_stale_fetch() {
    let cache = cache(Duration::from_secs(60));
    let (sender, receiver) = oneshot::channel();
    let mut stale = Box::pin(cache.get(key("s"), async move { Ok(vec![receiver.await.unwrap()]) }));
    assert!(poll!(&mut stale).is_pending());
    cache.invalidate("other");
    assert_eq!(cache.state.lock().unwrap().pending.len(), 1);
    cache.invalidate("s");
    assert_eq!(
        cache
            .get(key("s"), async { Ok(vec!["new".to_owned()]) })
            .await
            .unwrap(),
        ["new"]
    );
    sender.send("old".to_owned()).unwrap();
    assert_eq!(stale.await.unwrap(), ["old"]);
    cache.invalidate("other");
    assert_eq!(
        cache.get(key("s"), async { Ok(Vec::new()) }).await.unwrap(),
        ["new"]
    );
    cache.invalidate("s");
    assert!(
        cache
            .get(key("s"), async { Ok(Vec::new()) })
            .await
            .unwrap()
            .is_empty()
    );
}
#[tokio::test]
async fn last_waiter_cancels_fetch() {
    let cache = cache(Duration::from_secs(60));
    let (sender, receiver) = oneshot::channel::<String>();
    let mut first = Box::pin(cache.get(key("s"), async move { Ok(vec![receiver.await.unwrap()]) }));
    assert!(poll!(&mut first).is_pending());
    let mut second = Box::pin(cache.get(key("s"), async { Ok(Vec::new()) }));
    assert!(poll!(&mut second).is_pending());
    drop(first);
    assert!(!sender.is_closed());
    drop(second);
    assert!(sender.is_closed());
    assert!(cache.state.lock().unwrap().pending.is_empty());
}
#[tokio::test]
async fn zero_ttl_always_fetches() {
    let disabled = cache(Duration::ZERO);
    assert_eq!(
        disabled
            .get(key("s"), async { Ok(vec!["first".to_owned()]) })
            .await
            .unwrap(),
        ["first"]
    );
    assert!(
        disabled
            .get(key("s"), async { Ok(Vec::new()) })
            .await
            .unwrap()
            .is_empty()
    );
}
#[tokio::test]
async fn stale_lease_keeps_replacement() {
    let cache = cache(Duration::from_secs(60));
    let (old_sender, old_receiver) = oneshot::channel();
    let mut stale = Box::pin(cache.get(
        key("s"),
        async move { Ok(vec![old_receiver.await.unwrap()]) },
    ));
    assert!(poll!(&mut stale).is_pending());
    cache.invalidate("s");
    let (new_sender, new_receiver) = oneshot::channel();
    let mut fresh = Box::pin(cache.get(
        key("s"),
        async move { Ok(vec![new_receiver.await.unwrap()]) },
    ));
    assert!(poll!(&mut fresh).is_pending());
    old_sender.send("old".to_owned()).unwrap();
    assert_eq!(stale.await.unwrap(), ["old"]);
    let mut joined = Box::pin(cache.get(key("s"), async { Ok(Vec::new()) }));
    assert!(poll!(&mut joined).is_pending());
    new_sender.send("new".to_owned()).unwrap();
    assert_eq!(fresh.await.unwrap(), ["new"]);
    assert_eq!(joined.await.unwrap(), ["new"]);
}
#[tokio::test]
async fn failed_fetch_retries() {
    let cached = cache(Duration::from_secs(60));
    cached
        .get(key("s"), async {
            Err(DiscoveryError::Encoding(
                serde_json::from_str::<String>("!").unwrap_err(),
            ))
        })
        .await
        .unwrap_err();
    assert_eq!(
        cached
            .get(key("s"), async { Ok(vec!["retry".to_owned()]) })
            .await
            .unwrap(),
        ["retry"]
    );
}
#[tokio::test]
async fn pending_and_entry_limits() {
    let cache = cache(Duration::from_secs(60));
    let mut waiters = Box::pin(join_all(
        (0..1024_u32).map(|index| cache.get(key(&index.to_string()), pending())),
    ));
    assert!(poll!(&mut waiters).is_pending());
    cache
        .get(key("overflow"), async { Ok(vec!["uncached".to_owned()]) })
        .await
        .unwrap();
    assert!(
        cache
            .get(key("overflow"), async { Ok(Vec::new()) })
            .await
            .unwrap()
            .is_empty()
    );
    let mut shared = Box::pin(cache.get(key("0"), async { Ok(Vec::new()) }));
    assert!(poll!(&mut shared).is_pending());
    drop(shared);
    drop(waiters);
    entry_limit(&cache).await;
}
async fn entry_limit(cache: &DiscoveryCache<Vec<String>>) {
    for index in 0..1025_u32 {
        cache
            .get(key(&format!("{index:04}")), async {
                Ok(vec!["entry".to_owned()])
            })
            .await
            .unwrap();
    }
    assert_eq!(
        cache.state.lock().unwrap().entries.ttl_entries().len(),
        1024
    );
    assert!(
        cache
            .get(key("0000"), async { Ok(Vec::new()) })
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        cache
            .get(key("1024"), async { Ok(Vec::new()) })
            .await
            .unwrap(),
        ["entry"]
    );
}
#[tokio::test]
async fn oversized_results_are_not_stored() {
    let cache = cache(Duration::from_secs(60));
    let large = vec!["x".repeat(0xFFFC)];
    assert_eq!(
        cache
            .get(key("s"), async move { Ok(large) })
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        cache
            .get(key("s"), async { Ok(Vec::new()) })
            .await
            .unwrap()
            .is_empty()
    );
    let fitting = vec!["x".repeat(0xFFFB)];
    cache
        .get(key("fits"), async move { Ok(fitting) })
        .await
        .unwrap();
    assert_eq!(
        cache
            .get(key("fits"), async { Ok(Vec::new()) })
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn cached_numbers_are_lossless() {
    let cache = DiscoveryCache::<u128>::new(Duration::from_secs(60), Arc::new(TokioClock)).unwrap();
    assert_eq!(
        cache.get(key("s"), async { Ok(u128::MAX) }).await.unwrap(),
        u128::MAX
    );
    assert_eq!(
        cache.get(key("s"), async { Ok(0) }).await.unwrap(),
        u128::MAX
    );
}

use betterlite_context::local_ttl_cache::CacheValue;
#[tokio::test]
async fn corrupt_entries_are_errors() {
    let cache = cache(Duration::from_secs(60));
    let encoded = serde_json::to_string(&key("s")).unwrap();
    cache
        .state
        .lock()
        .unwrap()
        .entries
        .set(&encoded, CacheValue::Boolean(true), None)
        .unwrap();
    cache
        .get(key("s"), async { Ok(Vec::new()) })
        .await
        .unwrap_err();
    cache
        .state
        .lock()
        .unwrap()
        .entries
        .set(&encoded, CacheValue::Bytes(vec![254]), None)
        .unwrap();
    cache
        .get(key("s"), async { Ok(Vec::new()) })
        .await
        .unwrap_err();
}
