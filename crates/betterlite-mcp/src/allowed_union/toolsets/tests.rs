#![cfg(test)]
use crate::allowed_union::tests::support::{permissions, registry, strings, tool_rows, union};
use crate::allowed_union::toolsets::{ToolsetPermissions as _, ToolsetResolver};
use crate::allowed_union::{CacheValue, UnionSettings};
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::cached(false)]
#[case::fresh(true)]
#[tokio::test]
async fn cache_policy_and_writer(#[case] fresh: bool) {
    let registry = registry();
    let mut resolver = union(&registry);
    let cached = BTreeMap::from([("test-cached".to_owned(), strings(&["test-old"]))]);
    resolver.cache.cached = Some(CacheValue::Permissions(cached.clone()));
    resolver.reads.tools = tool_rows();
    resolver.settings.toolset_ttl_secs = 73;
    let ids = strings(&["test-z", "test-a"]);
    let actual = resolver
        .resolve_toolset_permissions(&ids, fresh)
        .await
        .unwrap();
    if fresh {
        assert_eq!(actual, permissions());
        assert_eq!(
            *resolver.reads.calls.lock().unwrap(),
            ["toolsets:test-z,test-a:true"]
        );
        assert_eq!(
            *resolver.cache.calls.lock().unwrap(),
            ["set:toolset_perms:test-a,test-z"]
        );
        assert_eq!(
            *resolver.cache.writes.lock().unwrap(),
            [(
                "toolset_perms:test-a,test-z".to_owned(),
                CacheValue::Permissions(permissions()),
                73
            )]
        );
    } else {
        assert_eq!(actual, cached);
        assert!(resolver.reads.calls.lock().unwrap().is_empty());
        assert_eq!(
            *resolver.cache.calls.lock().unwrap(),
            ["get:toolset_perms:test-a,test-z"]
        );
    }
}

#[tokio::test]
async fn miss_merges_native_names() {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.reads.tools = tool_rows();
    resolver.reads.tools.extend(tool_rows());
    assert_eq!(
        resolver
            .resolve_toolset_permissions(&strings(&["test-z", "test-a"]), false)
            .await
            .unwrap(),
        permissions()
    );
    assert_eq!(
        *resolver.reads.calls.lock().unwrap(),
        ["toolsets:test-z,test-a:false"]
    );
    assert_eq!(
        *resolver.cache.writes.lock().unwrap(),
        [(
            "toolset_perms:test-a,test-z".to_owned(),
            CacheValue::Permissions(permissions()),
            60
        )]
    );
    assert!(!UnionSettings::default().respects_scope);
    assert_eq!(UnionSettings::default().toolset_ttl_secs, 60);
    let encoded = serde_json::to_string(&CacheValue::Permissions(permissions())).unwrap();
    assert_eq!(
        encoded,
        r#"{"test-own":["test-prefixed_tool","test-second"]}"#
    );
    assert_eq!(
        serde_json::from_str::<CacheValue>(&encoded).unwrap(),
        CacheValue::Permissions(permissions())
    );
    assert_eq!(
        serde_json::to_string(&CacheValue::Submitted(strings(&["test-own"]))).unwrap(),
        r#"["test-own"]"#
    );
}

#[rstest]
#[case::read(false, "toolsets")]
#[case::write(false, "set")]
#[case::cache(false, "get")]
#[case::fresh_read(true, "toolsets")]
#[case::fresh_write(true, "set")]
#[case::fresh_skips_read(true, "get")]
#[tokio::test]
async fn failures_follow_freshness(#[case] fresh: bool, #[case] fault: &'static str) {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.cache.fault = Some(fault);
    resolver.reads.fault = Some(fault);
    resolver.reads.tools = tool_rows();
    let result = resolver
        .resolve_toolset_permissions(&strings(&["test-set"]), fresh)
        .await;
    if fresh && fault != "get" {
        assert_eq!(result.unwrap_err().to_string(), format!("test-{fault}"));
    } else if fresh {
        assert_eq!(result.unwrap(), permissions());
    } else {
        assert!(result.unwrap().is_empty());
    }
}

#[rstest]
#[case::no_ids(false, &[])]
#[case::no_database(true, &["test-set"])]
#[tokio::test]
async fn empty_without_reads(#[case] no_database: bool, #[case] ids: &[&str]) {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.reads.no_database = no_database;
    assert!(
        resolver
            .resolve_toolset_permissions(&strings(ids), false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(resolver.cache.calls.lock().unwrap().is_empty());
    assert!(resolver.reads.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wrong_shape_and_empty_hit() {
    let registry = registry();
    let mut resolver = union(&registry);
    let ids = strings(&["test-set"]);
    resolver.cache.cached = Some(CacheValue::Submitted(Vec::new()));
    assert!(
        resolver
            .resolve_toolset_permissions(&ids, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(resolver.reads.calls.lock().unwrap().is_empty());
    resolver.cache.cached = Some(CacheValue::Permissions(BTreeMap::new()));
    assert!(
        resolver
            .resolve_toolset_permissions(&ids, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(resolver.reads.calls.lock().unwrap().is_empty());
}

use crate::allowed_union::tests::support::logs;
use tracing::instrument::WithSubscriber as _;
#[tokio::test]
async fn cache_fault_is_warned() {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.cache.fault = Some("get");
    let (buffer, subscriber) = logs();
    resolver
        .resolve_toolset_permissions(&strings(&["test-set"]), false)
        .with_subscriber(subscriber)
        .await
        .unwrap();
    assert!(
        buffer
            .text()
            .contains("Failed to resolve toolset permissions")
    );
}

// the object permission reads resolve toolsets over the same rows and cache, with no grant source
#[tokio::test]
async fn the_resolver_alone_reads_the_rows_and_caches_them() {
    let registry = registry();
    let mut fakes = union(&registry);
    fakes.reads.tools = tool_rows();
    let resolver = ToolsetResolver {
        reads: &fakes.reads,
        cache: &fakes.cache,
        ttl_secs: 41,
    };
    let actual = resolver
        .resolve_toolset_permissions(&strings(&["test-z", "test-a"]), false)
        .await
        .unwrap();
    assert_eq!(actual, permissions());
    assert_eq!(
        *fakes.cache.writes.lock().unwrap(),
        [(
            "toolset_perms:test-a,test-z".to_owned(),
            CacheValue::Permissions(permissions()),
            41
        )]
    );
}
