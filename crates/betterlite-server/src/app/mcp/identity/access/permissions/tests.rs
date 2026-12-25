#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::auth_cache::keys::USER_NO_MCP_PERMISSION;
use betterlite_db::database_replica::availability::Availability;
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, ObjectPermissionReads as _,
};
use betterlite_mcp::auth::object_permission_hydration::record::AGENT_NO_PERMISSION_SENTINEL;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use rstest::rstest;

use super::ServerObjectPermissions;
use crate::app::mcp::toolsets::cache::AuthToolsetCache;
use crate::app::mcp::toolsets::store::ToolsetStore;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const LINK_KEY: &str = "user_object_permission_id:user-1";

// a proxy built from an empty config, so no database and the in-memory auth cache
pub(crate) fn detached() -> (Arc<ServerState>, ServerObjectPermissions) {
    let state = state_for(&empty_config());
    let reads = ServerObjectPermissions {
        state: Arc::downgrade(&state),
        database: None,
        cache: AuthToolsetCache {
            cache: Arc::clone(&state.shared.auth_cache),
        },
        toolsets: Arc::new(ToolsetStore {
            db: None,
            availability: Arc::new(Availability::default()),
            publish: redis_config_change_publisher(None),
        }),
        toolset_ttl_secs: 60,
    };
    (state, reads)
}

// _user_object_permission_id and _agent_object_permission_id: a sentinel, an id, or a miss for anything else
#[rstest]
#[case::user_sentinel(USER_NO_MCP_PERMISSION, CachedLink::NoPermission)]
#[case::agent_sentinel(AGENT_NO_PERMISSION_SENTINEL, CachedLink::NoPermission)]
#[case::linked("perm-1", CachedLink::Id(String::from("perm-1")))]
#[case::empty("", CachedLink::NoUsableLink)]
#[tokio::test]
async fn a_cached_link_reads_back_as_the_owner_wrote_it(
    #[case] stored: &str,
    #[case] expected: CachedLink,
) {
    let (_state, reads) = detached();
    assert_eq!(
        reads.cached_link(LINK_KEY).await.unwrap(),
        CachedLink::NoUsableLink
    );
    let ttl = reads.management_ttl();
    reads.store_link(LINK_KEY, stored, ttl).await.unwrap();
    assert_eq!(reads.cached_link(LINK_KEY).await.unwrap(), expected);
}

#[tokio::test]
async fn a_cached_value_that_is_no_text_is_a_miss() {
    let (state, reads) = detached();
    state
        .shared
        .auth_cache
        .async_set(Some(LINK_KEY), &7_i64, WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(
        reads.cached_link(LINK_KEY).await.unwrap(),
        CachedLink::NoUsableLink
    );
}

#[tokio::test]
async fn the_link_ttl_is_the_management_object_ttl_of_the_shared_cache() {
    let (state, reads) = detached();
    let expected = state.shared.auth_cache.management_object_ttl();
    assert!((reads.management_ttl() - expected).abs() < f64::EPSILON);
}

// without a prisma client the agent row is never read and the toolsets resolve to no grants, fresh or not
#[rstest]
#[case::cached(false)]
#[case::fresh(true)]
#[tokio::test]
async fn no_database_reads_no_agent_link_and_no_toolset_grants(#[case] fresh: bool) {
    let (_state, reads) = detached();
    assert!(!reads.has_database());
    assert_eq!(
        reads.agent_object_permission_link("agent-1").await.unwrap(),
        None
    );
    let ids = vec![String::from("toolset-a")];
    assert_eq!(
        reads.resolve_toolset_grants(&ids, fresh).await.unwrap(),
        BTreeMap::new()
    );
}
