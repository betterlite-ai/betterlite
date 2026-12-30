use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use indexmap::IndexMap;
use opentelemetry::Context;

use crate::cooldown_state::health::HealthSnapshot;
use crate::cooldown_state::record::CooldownRecord;
use crate::routing_value_store::RouteKey;

pub const DEFAULT_LOCAL_TTL_SECONDS: f64 = 600.0;
pub const DEFAULT_READ_EXPIRY_SECONDS: f64 = 10.0;
pub const DEFAULT_MAX_LOCAL_ENTRIES: usize = 200;
pub const DEFAULT_MAX_LAST_READS: usize = 1_000;

// A catalog read can return more values than it needs to promote into memory.
pub struct BackfillLimit(pub usize);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReadTierSettings {
    pub backfill_ttl_seconds: f64,
    pub read_expiry_seconds: f64,
    pub max_entries: usize,
    pub max_last_reads: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reservation {
    pub(crate) due: Vec<RouteKey>,
    pub(crate) previous: IndexMap<RouteKey, Option<f64>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PreparedRead<V> {
    pub local: Vec<Option<V>>,
    pub reservation: Reservation,
}

pub struct LocalEntry<V> {
    pub value: V,
    pub expires_at: f64,
}

pub(crate) struct LocalEntries<V> {
    // Equal deadlines leave in write order, so the first minimum is the earliest promotion.
    pub(crate) ordered: VecDeque<(RouteKey, LocalEntry<V>)>,
}

pub struct TierState<V> {
    pub(crate) entries: LocalEntries<V>,
    pub(crate) last_reads: IndexMap<RouteKey, f64>,
}

impl<V> Default for TierState<V> {
    fn default() -> Self {
        Self {
            entries: LocalEntries {
                ordered: VecDeque::new(),
            },
            last_reads: IndexMap::new(),
        }
    }
}

pub struct LocalTier<V> {
    pub settings: ReadTierSettings,
    pub clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub state: Mutex<TierState<V>>,
}

impl<V> LocalTier<V> {
    fn reserve(&self, state: &mut TierState<V>, key: &RouteKey, time: f64) {
        let Some(prior_limit) = self.settings.max_last_reads.checked_sub(1) else {
            return;
        };
        // The full map drops its oldest key before every assignment, a renewal included.
        if state.last_reads.len() > prior_limit {
            state.last_reads.shift_remove_index(0);
        }
        state.last_reads.insert(key.clone(), time);
    }

    pub fn release(&self, reservation: &Reservation) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for (key, previous) in &reservation.previous {
            match previous {
                Some(time) => self.reserve(&mut state, key, *time),
                None => {
                    state.last_reads.shift_remove(key);
                }
            }
        }
    }
}

impl<V> LocalTier<V>
where
    V: Clone,
{
    #[must_use]
    pub fn batch_get(&self, keys: &[RouteKey]) -> Vec<Option<V>> {
        let now = (self.clock)();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        keys.iter().map(|key| read(&mut state, key, now)).collect()
    }

    #[must_use]
    pub fn prepare(&self, keys: &[RouteKey]) -> PreparedRead<V> {
        let now = (self.clock)();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut local = Vec::with_capacity(keys.len());
        let mut due = Vec::new();
        let mut previous = IndexMap::new();
        for key in keys {
            let value = read(&mut state, key, now);
            local.push(value.clone());
            if value.is_some() {
                continue;
            }
            let last = state.last_reads.get(key).copied();
            let due_now = last.is_none_or(|earlier| {
                earlier.mul_add(-1.0_f64, now) >= self.settings.read_expiry_seconds
            });
            if due_now {
                previous.insert(key.clone(), last);
                self.reserve(&mut state, key, now);
                due.push(key.clone());
            }
        }
        drop(state);
        PreparedRead {
            local,
            reservation: Reservation { due, previous },
        }
    }

    pub fn apply(
        &self,
        keys: &[RouteKey],
        local: &[Option<V>],
        fetched: &BTreeMap<RouteKey, V>,
    ) -> Vec<Option<V>> {
        let skip = Context::map_current(|context| {
            context
                .get::<BackfillLimit>()
                .map_or(0, |limit| fetched.len().saturating_sub(limit.0))
        });
        let mut merged = Vec::with_capacity(keys.len());
        let mut promoted = Vec::new();
        for (key, stored) in keys.iter().zip(local) {
            match fetched.get(key) {
                Some(value) => {
                    push_unique(&mut promoted, key);
                    merged.push(Some(value.clone()));
                }
                None => merged.push(stored.clone()),
            }
        }
        let now = (self.clock)();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for key in promoted.iter().skip(skip) {
            if let Some(value) = fetched.get(key) {
                insert(&mut state, key, value, now, self.settings);
            }
        }
        drop(state);
        merged
    }

    pub fn backfill(&self, keys: &[RouteKey], values: &BTreeMap<RouteKey, V>) {
        let now = (self.clock)();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for key in keys {
            let Some(value) = values.get(key) else {
                continue;
            };
            if read(&mut state, key, now).is_none() {
                insert(&mut state, key, value, now, self.settings);
            }
        }
    }
}

fn read<V>(state: &mut TierState<V>, key: &RouteKey, now: f64) -> Option<V>
where
    V: Clone,
{
    let entry = state.entries.get(key)?;
    if now > entry.expires_at {
        state.entries.remove(key);
        return None;
    }
    Some(entry.value.clone())
}

fn insert<V>(
    state: &mut TierState<V>,
    key: &RouteKey,
    value: &V,
    now: f64,
    policy: ReadTierSettings,
) where
    V: Clone,
{
    let entry = LocalEntry {
        value: value.clone(),
        expires_at: now.mul_add(1.0_f64, policy.backfill_ttl_seconds),
    };
    state
        .entries
        .write(key.clone(), entry, now, policy.max_entries);
}

pub(super) fn push_unique(keys: &mut Vec<RouteKey>, key: &RouteKey) {
    if !keys.contains(key) {
        keys.push(key.clone());
    }
}

impl<V> LocalEntries<V> {
    #[must_use]
    pub(crate) fn get(&self, key: &RouteKey) -> Option<&LocalEntry<V>> {
        self.ordered
            .iter()
            .find_map(|(stored, entry)| (stored == key).then_some(entry))
    }

    pub(crate) fn remove(&mut self, key: &RouteKey) {
        if let Some(index) = self.ordered.iter().position(|(stored, _)| stored == key) {
            self.ordered.remove(index);
        }
    }

    // InMemoryCache.set_cache: prune at the reader's time, evict the earliest deadline, then keep a survivor's deadline
    fn write(&mut self, key: RouteKey, entry: LocalEntry<V>, now: f64, capacity: usize) {
        let Some(limit) = capacity.checked_sub(1) else {
            return;
        };
        self.ordered.retain(|(_, stored)| now < stored.expires_at);
        while self.ordered.len() > limit {
            let Some((index, _)) = self
                .ordered
                .iter()
                .enumerate()
                .min_by(|(_, left), (_, right)| left.1.expires_at.total_cmp(&right.1.expires_at))
            else {
                return;
            };
            self.ordered.remove(index);
        }
        if let Some((_, resident)) = self.ordered.iter_mut().find(|(stored, _)| stored == &key) {
            resident.value = entry.value;
            return;
        }
        self.ordered.push_back((key, entry));
    }
}

impl LocalEntries<CooldownRecord> {
    pub(crate) fn insert(&mut self, key: RouteKey, mut entry: LocalEntry<CooldownRecord>) {
        // Only a promotion correction shortens a running expiry, and it takes the slot its own removal frees.
        if self
            .get(&key)
            .is_some_and(|resident| entry.expires_at < resident.expires_at)
        {
            self.remove(&key);
            self.ordered.push_back((key, entry));
            return;
        }
        // Only add reaches this write, so the record's timestamp is this reader's clock.
        let now = entry.value.timestamp;
        // Eviction can remove the very key whose running expiry the caller kept.
        entry.expires_at = entry.value.cooldown_time.mul_add(1.0_f64, now);
        self.write(key, entry, now, DEFAULT_MAX_LOCAL_ENTRIES);
    }
}

impl LocalEntries<HealthSnapshot> {
    pub(crate) fn insert(&mut self, key: RouteKey, entry: LocalEntry<HealthSnapshot>) {
        self.remove(&key);
        self.ordered.push_back((key, entry));
    }
}
