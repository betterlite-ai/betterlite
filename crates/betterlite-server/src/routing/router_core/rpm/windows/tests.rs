#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache, DualCacheSettings};
use betterlite_models::decisions::Json;
use betterlite_router::usage_routing::window::{Counts, UsageWindows as _};
use indexmap::IndexMap;
use serde_json::Number;

use super::CacheWindows;
use crate::routing::routing_value_store::wall_clock;

const KEY: &str = "gpt:rpm:10-30";

fn windows() -> CacheWindows {
    let memory = LocalMemoryOps::new(1024, wall_clock()).unwrap();
    let settings = DualCacheSettings::from_environment(&BTreeMap::new());
    CacheWindows {
        cache: Arc::new(DualCache::new(Arc::new(memory), None, settings)),
        local_only: true,
    }
}

fn seed(windows: &CacheWindows, value: &Json) {
    windows.cache.set_cache(KEY, value, CacheOptions::default());
}

fn count(value: i64) -> Json {
    Json::Number(Number::from(value))
}

fn entries(counts: Counts) -> Vec<(String, i64)> {
    counts.into_iter().collect()
}

#[test]
fn a_missing_window_reads_cold() {
    assert_eq!(windows().read(KEY), Ok(None));
}

#[test]
fn a_window_that_is_no_map_reads_cold() {
    let windows = windows();
    seed(&windows, &count(4));
    assert_eq!(windows.read(KEY), Ok(None));
}

#[test]
fn a_seeded_window_reads_its_counts() {
    let windows = windows();
    seed(
        &windows,
        &Json::Object(IndexMap::from([
            ("b".to_owned(), count(2)),
            ("a".to_owned(), count(7)),
        ])),
    );
    let mut found = entries(windows.read(KEY).unwrap().unwrap());
    found.sort();
    assert_eq!(found, [("a".to_owned(), 7), ("b".to_owned(), 2)]);
}

#[test]
fn an_entry_that_is_no_integer_is_left_out() {
    let windows = windows();
    seed(
        &windows,
        &Json::Object(IndexMap::from([
            ("text".to_owned(), Json::Text("3".to_owned())),
            ("whole".to_owned(), count(3)),
        ])),
    );
    let counts = windows.read(KEY).unwrap().unwrap();
    assert_eq!(entries(counts), [("whole".to_owned(), 3)]);
}

#[test]
fn a_written_window_reads_back() {
    let windows = windows();
    let counts = Counts::from([("a".to_owned(), 5), ("b".to_owned(), 1)]);
    windows.write(KEY, &counts, 60).unwrap();
    assert_eq!(windows.read(KEY), Ok(Some(counts)));
}
