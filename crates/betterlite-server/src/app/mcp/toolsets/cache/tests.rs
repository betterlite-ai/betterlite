#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_cache::WriteOptions;
use betterlite_config::sections::mcp_toolset_storage::{MCPToolset, MCPToolsetTool};
use betterlite_mcp::allowed_union::CacheValue;
use betterlite_mcp::toolset_cache::{CachedToolset, ToolsetCache as _};
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::ToolsetCacheInvalidator as _;

use super::AuthToolsetCache;
use crate::routes::tests::{empty_config, state_for};

const UNION_ENTRY: &str = "toolset_perms:toolset-a,toolset-b";
const OTHER_UNION_ENTRY: &str = "toolset_perms:toolset-c";
const NAME_ENTRY: &str = "toolset_name:search-tools";
const UNRELATED_ENTRY: &str = "user_object_permission_id:user-1";

// the shared cache of a proxy built from an empty config, the one McpState reads
fn fresh() -> AuthToolsetCache {
    AuthToolsetCache {
        cache: Arc::clone(&state_for(&empty_config()).shared.auth_cache),
    }
}

fn toolset() -> MCPToolset {
    MCPToolset {
        toolset_id: String::from("toolset-a"),
        toolset_name: String::from("search-tools"),
        description: None,
        tools: vec![MCPToolsetTool {
            server_id: String::from("server-1"),
            tool_name: String::from("search"),
        }],
        created_at: None,
        created_by: None,
        updated_at: None,
        updated_by: None,
    }
}

// the four entries a live proxy holds: two union permission sets, one name lookup and a key the eviction must leave alone
async fn seeded() -> AuthToolsetCache {
    let cache = fresh();
    let permissions = CacheValue::Permissions(BTreeMap::from([(
        String::from("server-1"),
        vec![String::from("search")],
    )]));
    for key in [UNION_ENTRY, OTHER_UNION_ENTRY] {
        cache
            .cache
            .async_set(Some(key), &permissions, WriteOptions::default())
            .await
            .unwrap();
    }
    cache
        .set(NAME_ENTRY, &CachedToolset::Found(toolset()), 60.0_f64)
        .await;
    cache
        .cache
        .async_set(
            Some(UNRELATED_ENTRY),
            &String::from("perm-1"),
            WriteOptions::default(),
        )
        .await
        .unwrap();
    cache
}

fn present(cache: &AuthToolsetCache, key: &str) -> bool {
    cache.cache.get(key, true).is_some()
}

#[tokio::test]
async fn an_update_evicts_the_union_entries_naming_the_toolset_and_every_name_entry() {
    let cache = seeded().await;
    cache.invalidate(Some("toolset-b"));
    assert!(!present(&cache, UNION_ENTRY));
    assert!(!present(&cache, NAME_ENTRY));
    assert!(present(&cache, OTHER_UNION_ENTRY));
    assert!(present(&cache, UNRELATED_ENTRY));
}

#[tokio::test]
async fn a_create_evicts_every_toolset_entry_and_nothing_else() {
    let cache = seeded().await;
    cache.invalidate(None);
    assert!(!present(&cache, UNION_ENTRY));
    assert!(!present(&cache, OTHER_UNION_ENTRY));
    assert!(!present(&cache, NAME_ENTRY));
    assert!(present(&cache, UNRELATED_ENTRY));
}

#[tokio::test]
async fn the_name_lookup_reads_back_a_found_toolset_and_the_not_found_sentinel() {
    let cache = fresh();
    assert_eq!(cache.get(NAME_ENTRY).await, None);
    cache
        .set(NAME_ENTRY, &CachedToolset::Found(toolset()), 60.0_f64)
        .await;
    assert_eq!(
        cache.get(NAME_ENTRY).await,
        Some(CachedToolset::Found(toolset()))
    );
    cache
        .set("toolset_name:missing", &CachedToolset::NotFound, 60.0_f64)
        .await;
    assert_eq!(
        cache.cache.get("toolset_name:missing", true),
        Some(Json::Text(String::from("__not_found__")))
    );
    assert_eq!(
        cache.get("toolset_name:missing").await,
        Some(CachedToolset::NotFound)
    );
}

#[tokio::test]
async fn an_unreadable_entry_reads_as_a_miss() {
    let cache = fresh();
    cache
        .cache
        .async_set(
            Some(NAME_ENTRY),
            &String::from("not-a-toolset"),
            WriteOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(cache.get(NAME_ENTRY).await, None);
}

#[tokio::test]
async fn the_name_ttl_is_the_management_object_ttl_of_the_shared_cache() {
    let cache = fresh();
    let expected = cache.cache.management_object_ttl();
    assert!(expected > 1.0_f64);
    assert!((cache.management_object_ttl() - expected).abs() < f64::EPSILON);
}
