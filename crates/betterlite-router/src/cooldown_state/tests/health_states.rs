use std::sync::Arc;

use super::support::{
    MemoryHealth, TestClock, health, healthy, snapshot, unhealthy, unhealthy_ids,
};
use crate::cooldown_state::health::HealthSnapshot;

pub(crate) async fn run(name: &str) {
    match name {
        "set_states_keeps_an_unexpired_local_ttl" => set_states_keeps_the_local_ttl().await,
        "set_states_merges_and_prunes_the_expired" => set_states_merges().await,
        "set_states_prefers_the_shared_snapshot" => set_states_prefers_shared().await,
        "set_states_falls_back_to_the_local_copy" => set_states_falls_back().await,
        "a_missing_health_snapshot_marks_nothing_unhealthy" => {
            missing_snapshot_marks_nothing().await;
        }
        "an_explicitly_healthy_state_is_not_unhealthy" => a_healthy_state_is_not_unhealthy().await,
        "unhealthy_reads_the_shared_snapshot_once" => {
            unhealthy_reads_the_shared_snapshot_once().await;
        }
        _ => panic!("unknown case {name}"),
    }
}

async fn set_states_keeps_the_local_ttl() {
    let clock = TestClock::new();
    let shared = Arc::new(MemoryHealth::default());
    let cache = health(&clock, Arc::clone(&shared), 10.0);
    cache
        .set_states(&snapshot(&[("a", unhealthy(0.0))]))
        .await
        .unwrap();
    assert_eq!(cache.local_expiry(), Some(15.0_f64));
    clock.set(1.0);
    cache
        .set_states(&snapshot(&[("b", unhealthy(1.0))]))
        .await
        .unwrap();
    assert_eq!(cache.local_expiry(), Some(15.0_f64));
    clock.set(16.0);
    cache
        .set_states(&snapshot(&[("c", unhealthy(16.0))]))
        .await
        .unwrap();
    assert_eq!(cache.local_expiry(), Some(31.0_f64));
}

async fn set_states_merges() {
    let clock = TestClock::new();
    let existing = snapshot(&[("a", unhealthy(100.0)), ("b", unhealthy(0.0))]);
    let shared = Arc::new(MemoryHealth::with(existing));
    let cache = health(&clock, Arc::clone(&shared), 10.0);
    clock.set(100.0);
    cache
        .set_states(&snapshot(&[("c", unhealthy(100.0))]))
        .await
        .unwrap();
    assert_eq!(
        shared.writes(),
        vec![(
            snapshot(&[("a", unhealthy(100.0)), ("c", unhealthy(100.0))]),
            15.0_f64
        )]
    );
}

async fn set_states_prefers_shared() {
    let clock = TestClock::new();
    let shared = Arc::new(MemoryHealth::default());
    let cache = health(&clock, Arc::clone(&shared), 10.0);
    cache
        .set_states(&snapshot(&[("a", unhealthy(0.0))]))
        .await
        .unwrap();
    shared.set_raw(snapshot(&[("b", unhealthy(1.0))]));
    cache
        .set_states(&snapshot(&[("c", unhealthy(1.0))]))
        .await
        .unwrap();
    let writes = shared.writes();
    assert_eq!(writes.len(), 2);
    let merged = &writes[1].0;
    assert!(merged.contains_key("b"));
    assert!(merged.contains_key("c"));
    assert!(!merged.contains_key("a"));
}

async fn set_states_falls_back() {
    let clock = TestClock::new();
    let shared = Arc::new(MemoryHealth::default());
    let cache = health(&clock, Arc::clone(&shared), 10.0);
    cache
        .set_states(&snapshot(&[("a", unhealthy(0.0))]))
        .await
        .unwrap();
    shared.clear_raw();
    clock.set(1.0);
    cache
        .set_states(&snapshot(&[("c", unhealthy(1.0))]))
        .await
        .unwrap();
    assert_eq!(
        shared
            .writes()
            .last()
            .map(|(merged, ttl_seconds)| (merged.len(), *ttl_seconds)),
        Some((2, 15.0_f64))
    );
    assert_eq!(shared.writes()[1].0.get("a"), Some(&unhealthy(0.0)));
}

async fn missing_snapshot_marks_nothing() {
    let clock = TestClock::new();
    let shared = Arc::new(MemoryHealth::default());
    let cache = health(&clock, Arc::clone(&shared), 10.0);
    clock.set(50.0);
    assert!(cache.unhealthy().await.is_empty());
}

async fn a_healthy_state_is_not_unhealthy() {
    let clock = TestClock::new();
    let stored = snapshot(&[("a", healthy(1.0)), ("b", unhealthy(1.0))]);
    let shared = Arc::new(MemoryHealth::with(stored));
    let cache = health(&clock, Arc::clone(&shared), 10.0);
    clock.set(2.0);
    assert_eq!(cache.unhealthy().await, unhealthy_ids(&["b"]));
    assert_eq!(shared.read_count(), 1);
    // a state written without a verdict is healthy, which is how DeploymentHealthStateValue defaults it
    let decoded: HealthSnapshot =
        serde_json::from_str(r#"{"a": {"timestamp": 1.0}}"#).expect("the state decodes");
    assert_eq!(decoded.get("a").map(|state| state.is_healthy), Some(true));
}

// the shared answer lands in the memory tier, so a second read answers from memory without reading the shared tier again
async fn unhealthy_reads_the_shared_snapshot_once() {
    let clock = TestClock::new();
    let shared = Arc::new(MemoryHealth::with(snapshot(&[("a", unhealthy(1.0))])));
    let cache = health(&clock, Arc::clone(&shared), 10.0);
    clock.set(2.0);
    assert_eq!(cache.unhealthy().await, unhealthy_ids(&["a"]));
    shared.clear_raw();
    assert_eq!(cache.unhealthy().await, unhealthy_ids(&["a"]));
    assert_eq!(shared.read_count(), 1);
}
