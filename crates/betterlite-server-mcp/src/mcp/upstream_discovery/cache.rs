use super::{DiscoveryError, key::DiscoveryKey};
use betterlite_context::local_ttl_cache::{CacheValue, LocalTtlCache};
use betterlite_mcp::discovery_slots::clock::Clock;
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared, WeakShared};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
mod tests;

type Fetch<T> = BoxFuture<'static, Result<T, Arc<DiscoveryError>>>;
type Pending<T> = (Arc<()>, WeakShared<Fetch<T>>);
struct State<T> {
    entries: LocalTtlCache,
    pending: BTreeMap<DiscoveryKey, Pending<T>>,
}
pub struct DiscoveryCache<T> {
    ttl: Duration,
    state: Arc<Mutex<State<T>>>,
}
struct Lease<T> {
    key: DiscoveryKey,
    marker: Arc<()>,
    state: Arc<Mutex<State<T>>>,
}
impl<T> Drop for Lease<T> {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state
            .pending
            .get(&self.key)
            .is_some_and(|(marker, _)| Arc::ptr_eq(marker, &self.marker))
        {
            state.pending.remove(&self.key);
        }
    }
}
impl<T> DiscoveryCache<T>
where
    T: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    pub fn new(ttl: Duration, clock: Arc<dyn Clock>) -> Result<Self, DiscoveryError> {
        let origin = clock.now();
        let entries = LocalTtlCache::with_clock(
            Some(1024),
            None,
            Some(64),
            64,
            Arc::new(move || clock.now().saturating_duration_since(origin).as_secs_f64()),
        )?;
        Ok(Self {
            ttl,
            state: Arc::new(Mutex::new(State {
                entries,
                pending: BTreeMap::new(),
            })),
        })
    }
    pub fn invalidate(&self, server_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.pending.retain(|key, _| key.0 != server_id);
        for (encoded, _) in state.entries.ttl_entries() {
            if serde_json::from_str::<DiscoveryKey>(&encoded).is_ok_and(|key| key.0 == server_id) {
                state.entries.delete(&encoded);
            }
        }
    }
    pub async fn get<F>(&self, key: DiscoveryKey, fetch: F) -> Result<T, Arc<DiscoveryError>>
    where
        F: Future<Output = Result<T, DiscoveryError>> + Send + 'static,
    {
        if self.ttl.is_zero() {
            return fetch.await.map_err(Arc::new);
        }
        match self.select(key, fetch).map_err(Arc::new)? {
            Choice::Cached(items) => Ok(items),
            Choice::Shared(pending) => pending.await,
            Choice::Uncached(uncached) => uncached.await.map_err(Arc::new),
        }
    }
    fn select<F>(&self, key: DiscoveryKey, fetch: F) -> Result<Choice<T, F>, DiscoveryError>
    where
        F: Future<Output = Result<T, DiscoveryError>> + Send + 'static,
    {
        let encoded = serde_json::to_string(&key)?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(value) = state.entries.get(&encoded)? {
            drop(state);
            let CacheValue::Bytes(bytes) = value else {
                return Err(DiscoveryError::InvalidEntry);
            };
            let json = bytes
                .strip_prefix(&[u8::MAX])
                .ok_or(DiscoveryError::InvalidEntry)?;
            return Ok(Choice::Cached(serde_json::from_slice(json)?));
        }
        if let Some(pending) = state.pending.get(&key).and_then(|(_, weak)| weak.upgrade()) {
            drop(state);
            return Ok(Choice::Shared(pending));
        }
        if state.pending.len() >= 1024 {
            drop(state);
            return Ok(Choice::Uncached(fetch));
        }
        let pending = self.start_fetch(&mut state, key, encoded, fetch);
        drop(state);
        Ok(Choice::Shared(pending))
    }
    fn start_fetch<F>(
        &self,
        state: &mut State<T>,
        key: DiscoveryKey,
        encoded: String,
        fetch: F,
    ) -> Shared<Fetch<T>>
    where
        F: Future<Output = Result<T, DiscoveryError>> + Send + 'static,
    {
        let lease = Lease {
            key: key.clone(),
            marker: Arc::new(()),
            state: Arc::clone(&self.state),
        };
        let marker = Arc::clone(&lease.marker);
        let ttl = self.ttl;
        let pending = async move {
            let answer = fetch.await.map_err(Arc::new)?;
            store(&lease, &encoded, ttl, &answer).map_err(Arc::new)?;
            Ok(answer)
        }
        .boxed()
        .shared();
        if let Some(weak) = pending.downgrade() {
            state.pending.insert(key, (marker, weak));
        }
        pending
    }
}
enum Choice<T, F> {
    Cached(T),
    Shared(Shared<Fetch<T>>),
    Uncached(F),
}
fn store<T>(lease: &Lease<T>, encoded: &str, ttl: Duration, items: &T) -> Result<(), DiscoveryError>
where
    T: Serialize,
{
    let mut state = lease.state.lock().unwrap_or_else(PoisonError::into_inner);
    if state
        .pending
        .get(&lease.key)
        .is_some_and(|(marker, _)| Arc::ptr_eq(marker, &lease.marker))
    {
        // An invalid UTF-8 marker keeps LocalTtlCache from decoding JSON through its numeric value type.
        let mut bytes = vec![u8::MAX];
        bytes.extend(serde_json::to_vec(items)?);
        state
            .entries
            .set(encoded, CacheValue::Bytes(bytes), Some(ttl.as_secs_f64()))?;
    }
    drop(state);
    Ok(())
}
