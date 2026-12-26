use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use betterlite_auth::session_budget::cache::SessionBudgetCache as _;
use betterlite_cache::dual_cache::Ttl;
use betterlite_config::sections::sensitive_data_routing::Settings as SensitiveRoutingSettings;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_router::sensitive_data_routing::ports::SensitiveRoutingCache as _;
use rust_decimal::Decimal;
use tokio::sync::Mutex;

use super::super::budget_cache::UsageSessionBudgetCache;
use super::super::local_cache_key;
use super::super::routing_cache::UsageSensitiveRoutingCache;
use super::support::{
    BUDGET_AGENT, environment, memory_usage, redis_cache, redis_spend, session_agent,
};
use super::{
    agent_hooks, assert_budget_rejected, assert_memory_text, assert_memory_ttl, attach_hooks,
    charge, key_auth, keyed_routing_key, model_of, pre_call_passes, route_session, routing_key,
    session_request, spend_key,
};

#[test]
fn session_hooks_local_cache_key_bounds_only_oversized_keys() {
    let exact = "k".repeat(1_024_usize);
    let ordinary = local_cache_key(&exact);
    assert!(matches!(&ordinary, Cow::Borrowed(_)));
    assert_eq!(ordinary.as_ref(), exact.as_str());
    let oversized = "k".repeat(1_025_usize);
    let mapped = local_cache_key(&oversized);
    assert!(matches!(&mapped, Cow::Owned(_)));
    assert!(mapped.len() < 1_024_usize);
    assert!(mapped.starts_with("session-hook-local:"));
    assert_eq!(mapped, local_cache_key(&oversized));
    let longer = "k".repeat(1_026_usize);
    assert_ne!(mapped, local_cache_key(&longer));
    assert!(!mapped.contains("kkkk"));
}

#[tokio::test]
async fn session_hooks_budget_cache_maps_oversized_local_keys() {
    let cache = memory_usage();
    let port = UsageSessionBudgetCache {
        cache: Arc::clone(&cache),
        local_lock: Mutex::new(()),
    };
    let session_id = "s".repeat(1_100_usize);
    let key = spend_key(&session_id);
    assert!(key.len() > 1_024_usize);
    let local = local_cache_key(&key);
    assert_ne!(local.as_ref(), key.as_str());
    port.memory_set_spend(
        &key,
        CachedSpend::Number(Decimal::new(75_i64, 2_u32)),
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(
        port.memory_spend(&key).await,
        Some(CachedSpend::Text("0.75".to_owned()))
    );
    assert_memory_text(&cache, local.as_ref(), "0.75").await;
    assert_memory_ttl(&cache, local.as_ref(), Ttl::Expiry(30.0_f64)).await;
}

#[tokio::test]
async fn session_hooks_routing_cache_maps_oversized_local_keys() {
    let cache = memory_usage();
    let port = UsageSensitiveRoutingCache {
        cache: Arc::clone(&cache),
    };
    let session_id = "s".repeat(1_100_usize);
    let key = routing_key("default", &session_id);
    assert!(key.len() > 1_024_usize);
    let local = local_cache_key(&key);
    assert_ne!(local.as_ref(), key.as_str());
    port.memory_set(&key, "routed-model", Duration::from_secs(30))
        .await;
    assert_eq!(port.memory_get(&key).await, Some("routed-model".to_owned()));
    assert_memory_text(&cache, local.as_ref(), "routed-model").await;
    assert_memory_ttl(&cache, local.as_ref(), Ttl::Expiry(30.0_f64)).await;
}

#[tokio::test]
async fn session_hooks_budget_charges_long_session_ids_in_memory() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let session_id = "s".repeat(1_100_usize);
    let key = spend_key(&session_id);
    assert!(key.len() > 1_024_usize);
    let local = local_cache_key(&key);
    assert_ne!(local.as_ref(), key.as_str());
    charge(&hooks, "1.25", &session_id, "agent-1").await;
    assert_memory_text(&cache, local.as_ref(), "1.25").await;
    let message = format!(
        "Session budget exceeded for session {session_id}. Current spend: $1.2500, max_budget_per_session: $1.00."
    );
    assert_budget_rejected(&hooks, &session_agent("agent-1"), &session_id, &message).await;
}

#[tokio::test]
async fn session_hooks_oversized_keys_keep_redis_keys_unchanged() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let session_id = "s".repeat(1_100_usize);
    let key = spend_key(&session_id);
    charge(&hooks, "1.25", &session_id, "agent-1").await;
    assert_eq!(
        redis_spend(&redis, &key).await,
        Some(Decimal::new(125_i64, 2_u32))
    );
    let auth = key_auth("sk-long-redis");
    route_session(&hooks, &session_id, "redis-long-model", Some(&auth)).await;
    let routing = keyed_routing_key("sk-long-redis", &session_id);
    assert_eq!(
        redis
            .async_get_cache(&routing)
            .await
            .expect("the redis routing read"),
        Some(CachedValue::Text("redis-long-model".to_owned()))
    );
    let local = local_cache_key(&routing);
    assert_memory_text(&cache, local.as_ref(), "redis-long-model").await;
}

#[tokio::test]
async fn session_hooks_routing_routes_long_session_ids_in_memory() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let session_id = "s".repeat(1_100_usize);
    let auth = key_auth("sk-long-session");
    route_session(&hooks, &session_id, "routed-model", Some(&auth)).await;
    let key = keyed_routing_key("sk-long-session", &session_id);
    assert!(key.len() > 1_024_usize);
    let local = local_cache_key(&key);
    assert_ne!(local.as_ref(), key.as_str());
    assert_memory_text(&cache, local.as_ref(), "routed-model").await;
    let mut routed = session_request(&session_id);
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("routed-model"));
}
