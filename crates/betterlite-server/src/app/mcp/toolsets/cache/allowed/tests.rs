#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_cache::WriteOptions;
use betterlite_mcp::allowed_union::{CacheValue, ToolsetCache as _};

use crate::app::mcp::toolsets::cache::AuthToolsetCache;
use crate::routes::tests::{empty_config, state_for};

const UNION_ENTRY: &str = "toolset_perms:toolset-a";
const SUBMITTED_ENTRY: &str = "byom_submitted_servers:user-1";

fn fresh() -> AuthToolsetCache {
    AuthToolsetCache {
        cache: Arc::clone(&state_for(&empty_config()).shared.auth_cache),
    }
}

fn permissions() -> CacheValue {
    CacheValue::Permissions(BTreeMap::from([(
        String::from("server-1"),
        vec![String::from("search")],
    )]))
}

#[tokio::test]
async fn the_union_reads_back_what_it_cached() {
    let cache = fresh();
    assert_eq!(cache.get(UNION_ENTRY).await.unwrap(), None);
    cache.set(UNION_ENTRY, permissions(), 60).await.unwrap();
    let submitted = CacheValue::Submitted(vec![String::from("server-2")]);
    cache
        .set(SUBMITTED_ENTRY, submitted.clone(), 60)
        .await
        .unwrap();
    assert_eq!(cache.get(UNION_ENTRY).await.unwrap(), Some(permissions()));
    assert_eq!(cache.get(SUBMITTED_ENTRY).await.unwrap(), Some(submitted));
}

#[tokio::test]
async fn a_deleted_entry_is_read_again() {
    let cache = fresh();
    cache.set(SUBMITTED_ENTRY, permissions(), 60).await.unwrap();
    cache.delete(SUBMITTED_ENTRY).await.unwrap();
    assert_eq!(cache.get(SUBMITTED_ENTRY).await.unwrap(), None);
}

// a value of neither shape is a miss, as DualCache's failed read answers None
#[tokio::test]
async fn an_unreadable_entry_reads_as_a_miss() {
    let cache = fresh();
    cache
        .cache
        .async_set(Some(UNION_ENTRY), &42_i64, WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(cache.get(UNION_ENTRY).await.unwrap(), None);
}
