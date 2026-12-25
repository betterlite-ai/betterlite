#![cfg(test)]
use crate::allowed_union::CacheValue;
use crate::allowed_union::submitted::SubmittedServers as _;
use crate::allowed_union::tests::support::{auth, registry, strings, union};
use rstest::rstest;

#[rstest]
#[case::normal(None)]
#[case::cache_read(Some("get"))]
#[case::cache_write(Some("set"))]
#[tokio::test]
async fn misses_and_cache_faults(#[case] fault: Option<&'static str>) {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.cache.fault = fault;
    let caller = auth(r#"{"user_id":"test-user"}"#);
    assert_eq!(
        resolver.submitted_for(Some(&caller)).await,
        strings(&["test-own", "test-closed"])
    );
    assert_eq!(
        *resolver.reads.calls.lock().unwrap(),
        ["submitted:test-user"]
    );
    assert_eq!(
        *resolver.cache.writes.lock().unwrap(),
        [(
            "byom_submitted_servers:test-user".to_owned(),
            CacheValue::Submitted(strings(&["test-own", "test-closed", "test-gone"])),
            60
        )]
    );
}

#[rstest]
#[case::nonempty(&["test-closed", "test-gone"], &["test-closed"])]
#[case::empty(&[], &[])]
#[tokio::test]
async fn hits_are_filtered(#[case] cached: &[&str], #[case] expected: &[&str]) {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.cache.cached = Some(CacheValue::Submitted(strings(cached)));
    let caller = auth(r#"{"user_id":"test-user"}"#);
    assert_eq!(
        resolver.submitted_for(Some(&caller)).await,
        strings(expected)
    );
    assert!(resolver.reads.calls.lock().unwrap().is_empty());
    assert!(resolver.cache.writes.lock().unwrap().is_empty());
    assert_eq!(
        *resolver.cache.calls.lock().unwrap(),
        ["get:byom_submitted_servers:test-user"]
    );
}

#[tokio::test]
async fn database_fault_is_cached() {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.reads.fault = Some("submitted");
    let caller = auth(r#"{"user_id":"test-user"}"#);
    assert!(resolver.submitted_for(Some(&caller)).await.is_empty());
    assert_eq!(
        *resolver.cache.writes.lock().unwrap(),
        [(
            "byom_submitted_servers:test-user".to_owned(),
            CacheValue::Submitted(Vec::new()),
            60
        )]
    );
    assert!(resolver.submitted_for(None).await.is_empty());
    assert!(resolver.submitted_for(Some(&auth("{}"))).await.is_empty());
    assert_eq!(resolver.cache.writes.lock().unwrap().len(), 1);
}

#[rstest]
#[case::success(None)]
#[case::fault(Some("delete"))]
#[tokio::test]
async fn invalidates_key(#[case] fault: Option<&'static str>) {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.cache.fault = fault;
    resolver.invalidate_submitted(None).await;
    assert!(resolver.cache.calls.lock().unwrap().is_empty());
    let (buffer, subscriber) = logs();
    resolver
        .invalidate_submitted(Some("test-user"))
        .with_subscriber(subscriber)
        .await;
    if fault.is_some() {
        assert!(
            buffer
                .text()
                .contains("Failed to invalidate BYOM submitted MCP server cache")
        );
    }
    assert_eq!(
        *resolver.cache.calls.lock().unwrap(),
        ["delete:byom_submitted_servers:test-user"]
    );
}

#[tokio::test]
async fn wrong_shape_is_a_miss() {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.cache.cached = Some(CacheValue::Permissions(BTreeMap::new()));
    assert_eq!(
        resolver
            .submitted_for(Some(&auth(r#"{"user_id":"test-user"}"#)))
            .await,
        strings(&["test-own", "test-closed"])
    );
    assert_eq!(
        *resolver.reads.calls.lock().unwrap(),
        ["submitted:test-user"]
    );
}

use crate::allowed_union::tests::support::logs;
use std::collections::BTreeMap;
use tracing::instrument::WithSubscriber as _;
#[rstest]
#[case::read("get", "Failed to read BYOM submitted MCP server cache")]
#[case::write("set", "Failed to write BYOM submitted MCP server cache")]
#[case::database("submitted", "Failed to read BYOM submitted MCP servers from database")]
#[tokio::test]
async fn faults_are_warned(#[case] fault: &'static str, #[case] message: &str) {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.cache.fault = Some(fault);
    resolver.reads.fault = Some(fault);
    let (buffer, subscriber) = logs();
    resolver
        .submitted_for(Some(&auth(r#"{"user_id":"test-user"}"#)))
        .with_subscriber(subscriber)
        .await;
    assert!(buffer.text().contains(message));
}
