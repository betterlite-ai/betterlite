#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::CatalogDerived;
use crate::source::{CatalogSnapshot, CatalogStore};

#[test]
fn derived_builds_once_while_the_snapshot_stays() {
    let store = CatalogStore::default();
    let derived = CatalogDerived::default();
    let builds = AtomicUsize::new(0);
    let first = derived.get(&store.load(), |_, _| builds.fetch_add(1, Ordering::SeqCst));
    let second = derived.get(&store.load(), |_, _| builds.fetch_add(1, Ordering::SeqCst));
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(builds.load(Ordering::SeqCst), 1);
}

#[test]
fn derived_builds_again_after_a_swap_from_the_previous_value() {
    let store = CatalogStore::default();
    let derived = CatalogDerived::default();
    let first = derived.get(&store.load(), |_, previous: Option<&u32>| {
        previous.map_or(1_u32, |value| value.saturating_add(1))
    });
    store.store(Arc::new(CatalogSnapshot::default()));
    let second = derived.get(&store.load(), |_, previous: Option<&u32>| {
        previous.map_or(1_u32, |value| value.saturating_add(1))
    });
    assert_eq!(*first, 1_u32);
    assert_eq!(*second, 2_u32);
}

#[test]
fn derived_readers_of_one_store_share_the_rebuilt_value() {
    let store = Arc::new(CatalogStore::default());
    let reader = Arc::clone(&store);
    let derived = CatalogDerived::default();
    let before = derived.get(&reader.load(), |_, _| 0_usize);
    store.store(Arc::new(CatalogSnapshot::default()));
    let rebuilt = derived.get(&store.load(), |_, _| 1_usize);
    let shared = derived.get(&reader.load(), |_, _| 2_usize);
    assert_eq!(*before, 0_usize);
    assert_eq!(*rebuilt, 1_usize);
    assert!(Arc::ptr_eq(&rebuilt, &shared));
}
