use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use betterlite_auth::rejection_provider::{DeploymentSnapshot as _, ProviderResolution as _};
use betterlite_auth::resolved_key::credential::safe_hash_api_key;
use betterlite_auth::session_budget::INCREMENT_SPEND_SCRIPT;
use betterlite_auth::session_budget::cache::SessionBudgetCache as _;
use betterlite_auth::session_budget::error::SessionBudgetError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache, Ttl};
use betterlite_config::sections::sensitive_data_routing::Settings as SensitiveRoutingSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::rate_limit::{
    InvalidRateLimitHeader, ProxyRateLimitError, ProxyRateLimitErrorInit,
};
use betterlite_models::decisions::Json;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::structured::Payload;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_counters::RedisCountersError;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_router::sensitive_data_routing::ports::SensitiveRoutingCache as _;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use redis::Value;
use rust_decimal::Decimal;
use serde_json::Number;
use tokio::sync::Mutex;

use super::super::budget_cache::{
    NUMBER_KEY, UsageSessionBudgetCache, increment_amount, spend_cache_json,
    spend_from_cached_value, spend_from_json,
};
use super::super::budget_hook::{budget_error, budget_request};
use super::super::fields::{SessionPrincipal, routing_session_id};
use super::super::router_ports::{HandleDeploymentSnapshot, HandleProviderResolution};
use super::super::routing_cache::{RoutingCacheError, UsageSensitiveRoutingCache};
use super::support::{
    ClosedGate, TtlClosedGate, auth_fields, json, memory_usage, redis_cache, redis_spend,
    redis_with, request, router_handle,
};
use super::{
    assert_memory_text, attach_hooks, metadata_of, model_of, pre_call_passes, route_session,
    routing_key,
};
use crate::guardrails::callback_caps::errors::{ProxyHookError, is_client_error};
use crate::proxy_router::handle::RouterHandle;

#[test]
fn session_hooks_principal_reads_auth_fields() {
    let auth = auth_fields(&[
        ("api_key", "sk-test"),
        ("user_id", "user-1"),
        ("team_id", "team-1"),
        ("org_id", "org-1"),
        ("agent_id", "agent-1"),
    ]);
    let principal = SessionPrincipal::from(&auth);
    let normalized = safe_hash_api_key("sk-test");
    let digest = format!(
        "key:{}",
        hash_token(&format!("sensitive-routing-key:{normalized}"))
    );
    assert_eq!(principal.tenant.as_deref(), Some(digest.as_str()));
    assert_eq!(principal.user_id.as_deref(), Some("user-1"));
    assert_eq!(principal.team_id.as_deref(), Some("team-1"));
    assert_eq!(principal.org_id.as_deref(), Some("org-1"));
    let token_only = auth_fields(&[
        ("token", "shared-token"),
        ("user_id", "user-1"),
        ("team_id", "team-1"),
        ("org_id", "org-1"),
        ("agent_id", "agent-1"),
    ]);
    let unkeyed = SessionPrincipal::from(&token_only);
    assert_eq!(unkeyed.tenant.as_deref(), None);
    assert_eq!(unkeyed.user_id.as_deref(), Some("user-1"));
    assert_eq!(unkeyed.team_id.as_deref(), Some("team-1"));
    assert_eq!(unkeyed.org_id.as_deref(), Some("org-1"));
    let anonymous_auth = auth_fields(&[]);
    let anonymous = SessionPrincipal::from(&anonymous_auth);
    assert_eq!(anonymous.tenant.as_deref(), None);
    assert_eq!(anonymous.user_id.as_deref(), None);
    assert_eq!(anonymous.team_id.as_deref(), None);
    assert_eq!(anonymous.org_id.as_deref(), None);
}

fn session_of(text: &str) -> Option<String> {
    routing_session_id(&request(text))
}

#[test]
fn session_hooks_budget_request_projects_model_and_session_ids() {
    let data = request(
        r#"{"model":"gpt-4o","messages":[{"role":"user","content":"large media"}],"metadata":{"session_id":"s1","other":"dropped"},"litellm_metadata":{"session_id":"s2","agent_id":"dropped"},"litellm_session_id":"ignored"}"#,
    );
    let expected = serde_json::from_str::<Json>(
        r#"{"model":"gpt-4o","metadata":{"session_id":"s1"},"litellm_metadata":{"session_id":"s2"}}"#,
    )
    .expect("the projected JSON");
    assert_eq!(budget_request(&data), expected);
    let ignored = request(
        r#"{"model":5,"messages":[],"metadata":{"session_id":5},"litellm_metadata":"none","litellm_session_id":"ignored"}"#,
    );
    assert_eq!(budget_request(&ignored), Json::Object(IndexMap::new()));
}

#[test]
fn session_hooks_routing_session_id_reads_the_three_sources() {
    let all = r#"{"litellm_session_id":"top","metadata":{"session_id":"meta"},"litellm_metadata":{"session_id":"lm"}}"#;
    assert_eq!(session_of(all), Some("top".to_owned()));
    assert_eq!(
        session_of(r#"{"metadata":{"session_id":"meta"},"litellm_metadata":{"session_id":"lm"}}"#),
        Some("meta".to_owned())
    );
    assert_eq!(
        session_of(r#"{"litellm_metadata":{"session_id":"lm"}}"#),
        Some("lm".to_owned())
    );
    assert_eq!(
        session_of(r#"{"litellm_session_id":"","metadata":{"session_id":"meta"}}"#),
        Some("meta".to_owned())
    );
    let nulls = r#"{"litellm_session_id":null,"metadata":{"session_id":null},"litellm_metadata":{"session_id":"lm"}}"#;
    assert_eq!(session_of(nulls), Some("lm".to_owned()));
    assert_eq!(
        session_of(r#"{"metadata":"oops","litellm_metadata":{"session_id":"lm"}}"#),
        Some("lm".to_owned())
    );
}

#[test]
fn session_hooks_routing_session_id_stringifies_integers_and_skips_invalid() {
    assert_eq!(
        session_of(r#"{"litellm_session_id":42}"#),
        Some("42".to_owned())
    );
    assert_eq!(
        session_of(r#"{"metadata":{"session_id":-7}}"#),
        Some("-7".to_owned())
    );
    assert_eq!(
        session_of(r#"{"litellm_session_id":true,"metadata":{"session_id":"meta"}}"#),
        Some("meta".to_owned())
    );
    assert_eq!(
        session_of(r#"{"metadata":{"other":"value"},"litellm_metadata":["x"]}"#),
        None
    );
    assert_eq!(session_of(r#"{"model":"gpt-4o"}"#), None);
}

#[test]
fn session_hooks_budget_error_maps_exceeded_to_429() {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: Payload::String("limit reached".to_owned()),
        headers: Some(BTreeMap::from([(
            "Retry-After".to_owned(),
            Payload::String("30".to_owned()),
        )])),
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .expect("the rate limit error");
    let error = budget_error(
        Some("agent-1"),
        &SessionBudgetError::Exceeded(Box::new(limited)),
    );
    assert!(is_client_error(&error));
    let ProxyHookError::Proxy(exception) = &error else {
        panic!("a proxy exception");
    };
    assert_eq!(exception.message, "limit reached");
    assert_eq!(exception.error_type, "throttling_error");
    assert_eq!(exception.code, "429");
    assert_eq!(exception.openai_code.as_deref(), Some("429"));
    assert_eq!(exception.param, None);
    assert_eq!(
        exception.headers,
        BTreeMap::from([("retry-after".to_owned(), "30".to_owned())])
    );
    assert!(exception.provider_specific_fields.is_empty());
}

#[test]
fn session_hooks_budget_error_maps_invalid_budgets_to_500() {
    let source = serde_json::from_str::<Json>("{").expect_err("the invalid JSON");
    let broken = budget_error(
        Some("agent-7"),
        &SessionBudgetError::BudgetJson {
            agent_id: "agent-7".to_owned(),
            source,
        },
    );
    assert_eq!(
        broken,
        ProxyHookError::Http {
            status: 500_u16,
            detail: "agent agent-7 has a max_budget_per_session that is not valid JSON".to_owned(),
        }
    );
    assert!(!is_client_error(&broken));
    let invalid = budget_error(
        Some("agent-8"),
        &SessionBudgetError::InvalidBudget {
            agent_id: "agent-8".to_owned(),
        },
    );
    assert_eq!(
        invalid,
        ProxyHookError::Http {
            status: 500_u16,
            detail: "agent agent-8 has a max_budget_per_session that is not a number".to_owned(),
        }
    );
}

#[test]
fn session_hooks_budget_error_maps_rejections_to_500() {
    let rejection = SessionBudgetError::Rejection(InvalidRateLimitHeader::Name {
        name: "bad name".to_owned(),
    });
    let named = budget_error(Some("agent-9"), &rejection);
    assert_eq!(
        named,
        ProxyHookError::Http {
            status: 500_u16,
            detail: "agent agent-9 could not build the session budget rejection: rate limit header name \"bad name\" is not a valid HTTP header name".to_owned(),
        }
    );
    let unnamed = budget_error(None, &rejection);
    let ProxyHookError::Http { status, detail } = unnamed else {
        panic!("a 500 error");
    };
    assert_eq!(status, 500_u16);
    assert!(detail.starts_with("agent unknown could not build the session budget rejection: "));
}

#[tokio::test]
async fn session_hooks_budget_cache_memory_round_trip_numbers() {
    let cache = memory_usage();
    let port = UsageSessionBudgetCache {
        cache: Arc::clone(&cache),
        local_lock: Mutex::new(()),
    };
    assert!(!port.redis_configured());
    assert!(port.register_increment_script("return 1").is_none());
    assert_eq!(
        port.redis_spend("missing").await.expect("the redis read"),
        None
    );
    assert_eq!(port.memory_spend("missing").await, None);
    assert_eq!(port.memory_spend("missing").now_or_never(), Some(None));
    let ttl = Duration::from_secs(3600);
    port.memory_set_spend("key", CachedSpend::Number(Decimal::new(75_i64, 2_u32)), ttl)
        .await;
    assert_eq!(
        port.memory_spend("key").await,
        Some(CachedSpend::Text("0.75".to_owned()))
    );
    assert_eq!(
        cache.async_get_cache("key", true).await,
        Some(Json::Text("0.75".to_owned()))
    );
    assert_eq!(
        cache.async_get_ttl("key").await.expect("the memory ttl"),
        Some(Ttl::Expiry(3600.0_f64))
    );
    port.memory_set_spend(
        "key",
        CachedSpend::Number(Decimal::new(150_i64, 2_u32)),
        ttl,
    )
    .await;
    assert_eq!(
        port.memory_spend("key").await,
        Some(CachedSpend::Text("1.50".to_owned()))
    );
}

#[tokio::test]
async fn session_hooks_budget_cache_memory_round_trip_text() {
    let cache = memory_usage();
    let port = UsageSessionBudgetCache {
        cache: Arc::clone(&cache),
        local_lock: Mutex::new(()),
    };
    let ttl = Duration::from_secs(3600);
    let exact = "1.2345678901234567890123".to_owned();
    port.memory_set_spend("text", CachedSpend::Text(exact.clone()), ttl)
        .await;
    assert_eq!(
        port.memory_spend("text").await,
        Some(CachedSpend::Text(exact.clone()))
    );
    assert_eq!(
        cache.async_get_cache("text", true).await,
        Some(Json::Text(exact))
    );
    let quoted = "1\"2".to_owned();
    port.memory_set_spend("quoted", CachedSpend::Text(quoted.clone()), ttl)
        .await;
    assert_eq!(
        port.memory_spend("quoted").await,
        Some(CachedSpend::Text(quoted))
    );
    port.memory_set_spend("bad", CachedSpend::Unreadable, ttl)
        .await;
    assert_eq!(
        port.memory_spend("bad").await,
        Some(CachedSpend::Unreadable)
    );
    assert_eq!(
        cache.async_get_cache("bad", true).await,
        Some(Json::Object(IndexMap::new()))
    );
}

#[test]
fn session_hooks_budget_cache_maps_json_spends() {
    assert_eq!(spend_from_json(Json::Null), None);
    assert_eq!(
        spend_from_json(Json::Bool(true)),
        Some(CachedSpend::Number(Decimal::ONE))
    );
    assert_eq!(
        spend_from_json(Json::Bool(false)),
        Some(CachedSpend::Number(Decimal::ZERO))
    );
    assert_eq!(
        spend_from_json(Json::Number(Number::from(3_i64))),
        Some(CachedSpend::Number(Decimal::from(3_i64)))
    );
    let decimal = json("2.5");
    assert_eq!(
        spend_from_json(decimal),
        Some(CachedSpend::Number(Decimal::new(25_i64, 1_u32)))
    );
    assert_eq!(
        spend_from_json(Json::Text("2.5".to_owned())),
        Some(CachedSpend::Text("2.5".to_owned()))
    );
    assert_eq!(
        spend_from_json(Json::List(Vec::new())),
        Some(CachedSpend::Unreadable)
    );
    assert_eq!(
        spend_from_json(Json::Object(IndexMap::new())),
        Some(CachedSpend::Unreadable)
    );
}

#[test]
fn session_hooks_budget_cache_maps_redis_scalars() {
    assert_eq!(spend_from_cached_value(CachedValue::Null), None);
    assert_eq!(
        spend_from_cached_value(CachedValue::Boolean(true)),
        Some(CachedSpend::Number(Decimal::ONE))
    );
    assert_eq!(
        spend_from_cached_value(CachedValue::Boolean(false)),
        Some(CachedSpend::Number(Decimal::ZERO))
    );
    assert_eq!(
        spend_from_cached_value(CachedValue::Text("1.25".to_owned())),
        Some(CachedSpend::Text("1.25".to_owned()))
    );
    assert_eq!(
        spend_from_cached_value(CachedValue::Number(Number::from(4_i64))),
        Some(CachedSpend::Number(Decimal::from(4_i64)))
    );
    assert_eq!(
        spend_from_cached_value(CachedValue::Array(Vec::new())),
        Some(CachedSpend::Unreadable)
    );
}

#[test]
fn session_hooks_budget_cache_maps_redis_number_markers() {
    let marker = BTreeMap::from([(NUMBER_KEY.to_owned(), CachedValue::Text("0.75".to_owned()))]);
    assert_eq!(
        spend_from_cached_value(CachedValue::Object(marker)),
        Some(CachedSpend::Number(Decimal::new(75_i64, 2_u32)))
    );
    let extra = BTreeMap::from([
        (NUMBER_KEY.to_owned(), CachedValue::Text("0.75".to_owned())),
        ("other".to_owned(), CachedValue::Text("x".to_owned())),
    ]);
    assert_eq!(
        spend_from_cached_value(CachedValue::Object(extra)),
        Some(CachedSpend::Unreadable)
    );
    let bad_marker = BTreeMap::from([(NUMBER_KEY.to_owned(), CachedValue::Null)]);
    assert_eq!(
        spend_from_cached_value(CachedValue::Object(bad_marker)),
        Some(CachedSpend::Unreadable)
    );
    let bad_digits =
        BTreeMap::from([(NUMBER_KEY.to_owned(), CachedValue::Text("nope".to_owned()))]);
    assert_eq!(
        spend_from_cached_value(CachedValue::Object(bad_digits)),
        Some(CachedSpend::Unreadable)
    );
    let plain = BTreeMap::from([("other".to_owned(), CachedValue::Text("x".to_owned()))]);
    assert_eq!(
        spend_from_cached_value(CachedValue::Object(plain)),
        Some(CachedSpend::Unreadable)
    );
}

#[test]
fn session_hooks_budget_cache_encodes_memory_spends() {
    assert_eq!(
        spend_cache_json(CachedSpend::Number(Decimal::new(75_i64, 2_u32))),
        Json::Text("\"0.75\"".to_owned())
    );
    assert_eq!(
        spend_cache_json(CachedSpend::Text("1.5".to_owned())),
        Json::Text(r#""1.5""#.to_owned())
    );
    assert_eq!(
        spend_cache_json(CachedSpend::Text("1\"2".to_owned())),
        Json::Text(r#""1\"2""#.to_owned())
    );
    assert_eq!(
        spend_cache_json(CachedSpend::Unreadable),
        Json::Object(IndexMap::new())
    );
}

fn assert_unexpected_increment_reply(error: &RedisCacheError) {
    let RedisCacheError::Counters(RedisCountersError::UnexpectedReply { operation }) = error else {
        panic!("an unexpected reply error, got {error:?}");
    };
    assert_eq!(*operation, "session budget increment");
}

#[test]
fn session_hooks_budget_cache_parses_increment_replies() {
    assert_eq!(
        increment_amount(Value::Int(2)).expect("the integer"),
        Decimal::from(2_i64)
    );
    assert_eq!(
        increment_amount(Value::BulkString(b"0.750".to_vec())).expect("the bulk string"),
        Decimal::new(750_i64, 3_u32)
    );
    assert_eq!(
        increment_amount(Value::SimpleString(" 2.5 ".to_owned())).expect("the simple string"),
        Decimal::new(25_i64, 1_u32)
    );
    assert_eq!(
        increment_amount(Value::Double(0.75_f64)).expect("the double"),
        Decimal::new(75_i64, 2_u32)
    );
    assert_bad_reply(Value::BulkString(b"abc".to_vec()));
    assert_bad_reply(Value::BulkString(vec![0xff_u8]));
    assert_bad_reply(Value::SimpleString("nope".to_owned()));
    assert_bad_reply(Value::Nil);
    assert_bad_reply(Value::Array(Vec::new()));
    assert_bad_reply(Value::Okay);
    assert_bad_reply(Value::Boolean(true));
    assert_bad_reply(Value::Map(Vec::new()));
}

fn assert_bad_reply(reply: Value) {
    let error = increment_amount(reply).expect_err("the bad reply");
    assert_unexpected_increment_reply(&error);
}

async fn redis_ports(fixture: &RedisFixture) -> (Arc<RedisCache>, Arc<DualCache<LocalMemoryOps>>) {
    let redis = redis_cache(fixture).await;
    let cache = memory_usage();
    cache.attach_redis_cache(Some(Arc::clone(&redis)), None);
    (redis, cache)
}

#[tokio::test]
async fn session_hooks_budget_local_update_finishes_in_one_poll_with_redis_attached() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let (redis, cache) = redis_ports(&fixture).await;
    let port = UsageSessionBudgetCache {
        cache,
        local_lock: Mutex::new(()),
    };
    let key = "{session_budget:local}:spend";
    let update = async {
        assert_eq!(port.memory_spend(key).await, None);
        port.memory_set_spend(
            key,
            CachedSpend::Number(Decimal::ONE),
            Duration::from_secs(60),
        )
        .await;
        port.memory_spend(key).await
    };
    assert_eq!(
        update.now_or_never(),
        Some(Some(CachedSpend::Text("1".to_owned())))
    );
    assert_eq!(
        redis.async_get_cache(key).await.expect("the redis read"),
        None
    );
}

#[tokio::test]
async fn session_hooks_budget_cache_runs_the_redis_script() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let (redis, cache) = redis_ports(&fixture).await;
    let port = UsageSessionBudgetCache {
        cache,
        local_lock: Mutex::new(()),
    };
    assert!(port.redis_configured());
    let script = port
        .register_increment_script(INCREMENT_SPEND_SCRIPT)
        .expect("the increment script");
    let key = "{session_budget:direct}:spend";
    let ttl = Duration::from_secs(9);
    let first = port
        .run_increment_script(&script, key, Decimal::new(75_i64, 2_u32), ttl)
        .await
        .expect("the script run");
    assert_eq!(first, Decimal::new(75_i64, 2_u32));
    assert_eq!(
        port.redis_spend(key).await.expect("the redis read"),
        Some(CachedSpend::Number(Decimal::new(75_i64, 2_u32)))
    );
    assert_eq!(
        redis_spend(&redis, key).await,
        Some(Decimal::new(75_i64, 2_u32))
    );
    let seconds = redis
        .async_get_ttl(key)
        .await
        .expect("the redis ttl")
        .expect("a ttl");
    assert!(seconds > 0_i64 && seconds <= 9_i64);
    assert_eq!(
        port.redis_spend("missing-key")
            .await
            .expect("the redis read"),
        None
    );
}

#[tokio::test]
async fn session_hooks_budget_cache_accumulates_redis_script_spend() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let (redis, cache) = redis_ports(&fixture).await;
    let port = UsageSessionBudgetCache {
        cache,
        local_lock: Mutex::new(()),
    };
    let script = port
        .register_increment_script(INCREMENT_SPEND_SCRIPT)
        .expect("the increment script");
    let key = "{session_budget:accumulate}:spend";
    let ttl = Duration::from_secs(9);
    let first = port
        .run_increment_script(&script, key, Decimal::new(75_i64, 2_u32), ttl)
        .await
        .expect("the first script run");
    assert_eq!(first, Decimal::new(75_i64, 2_u32));
    let second = port
        .run_increment_script(&script, key, Decimal::new(25_i64, 2_u32), ttl)
        .await
        .expect("the second script run");
    assert_eq!(second, Decimal::ONE);
    assert_eq!(redis_spend(&redis, key).await, Some(Decimal::ONE));
}

#[tokio::test]
async fn session_hooks_budget_cache_reports_bad_increment_replies() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let (_, cache) = redis_ports(&fixture).await;
    let port = UsageSessionBudgetCache {
        cache,
        local_lock: Mutex::new(()),
    };
    let explicit = port
        .register_increment_script(INCREMENT_SPEND_SCRIPT)
        .expect("the increment script");
    let memory_port = UsageSessionBudgetCache {
        cache: memory_usage(),
        local_lock: Mutex::new(()),
    };
    let missing_tier = memory_port
        .run_increment_script(&explicit, "key", Decimal::ONE, Duration::from_secs(9))
        .await
        .expect_err("the missing redis tier");
    assert_unexpected_increment_reply(&missing_tier);
    let bad_script = port
        .register_increment_script("return 'not-a-number'")
        .expect("the bad script");
    let bad = port
        .run_increment_script(
            &bad_script,
            "{session_budget:bad}:spend",
            Decimal::ONE,
            Duration::from_secs(9),
        )
        .await
        .expect_err("the bad reply");
    assert_unexpected_increment_reply(&bad);
    assert_eq!(
        memory_port
            .redis_spend("key")
            .await
            .expect("the memory port"),
        None
    );
}

#[tokio::test]
async fn session_hooks_routing_cache_memory_side_redis_absent() {
    let cache = memory_usage();
    let port = UsageSensitiveRoutingCache {
        cache: Arc::clone(&cache),
    };
    assert!(!port.redis_configured());
    assert_eq!(port.redis_get("key").await.expect("the redis read"), None);
    assert_eq!(port.redis_ttl("key").await.expect("the redis ttl"), None);
    port.redis_set("key", "ignored", Duration::from_secs(30))
        .await
        .expect("the redis set");
    assert_eq!(cache.async_get_cache("key", true).await, None);
    assert_eq!(port.memory_get("key").await, None);
}

#[tokio::test]
async fn session_hooks_routing_cache_memory_side_round_trips_text() {
    let cache = memory_usage();
    let port = UsageSensitiveRoutingCache {
        cache: Arc::clone(&cache),
    };
    port.memory_set("key", "routed-model", Duration::from_secs(30))
        .await;
    assert_eq!(
        port.memory_get("key").await,
        Some("routed-model".to_owned())
    );
    assert_eq!(
        cache.async_get_cache("key", true).await,
        Some(Json::Text("routed-model".to_owned()))
    );
    assert_eq!(
        cache.async_get_ttl("key").await.expect("the memory ttl"),
        Some(Ttl::Expiry(30.0_f64))
    );
    port.memory_set("numeric", "123", Duration::from_secs(30))
        .await;
    assert_eq!(port.memory_get("numeric").await, Some("123".to_owned()));
}

#[tokio::test]
async fn session_hooks_routing_cache_memory_side_ignores_non_text() {
    let cache = memory_usage();
    let port = UsageSensitiveRoutingCache {
        cache: Arc::clone(&cache),
    };
    let options = CacheOptions {
        ttl: Some(30.0_f64),
        local_only: true,
        refresh_ttl: false,
    };
    cache
        .async_set_cache("bool", &Json::Bool(true), options)
        .await;
    assert_eq!(port.memory_get("bool").await, None);
    cache
        .async_set_cache("number", &Json::Number(Number::from(7_i64)), options)
        .await;
    assert_eq!(port.memory_get("number").await, None);
    cache
        .async_set_cache("list", &Json::List(Vec::new()), options)
        .await;
    assert_eq!(port.memory_get("list").await, None);
}

#[tokio::test]
async fn session_hooks_routing_cache_redis_side_reads_text_only() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let (redis, cache) = redis_ports(&fixture).await;
    let port = UsageSensitiveRoutingCache { cache };
    assert!(port.redis_configured());
    assert_eq!(
        port.redis_get("missing").await.expect("the redis read"),
        None
    );
    assert_eq!(
        port.redis_ttl("missing").await.expect("the redis ttl"),
        None
    );
    let _seeded = redis
        .values
        .async_set_cache(Some("seeded"), "routed-seed", Some(60.0_f64), false)
        .await
        .expect("the seeded route");
    assert_eq!(
        port.redis_get("seeded").await.expect("the redis read"),
        Some("routed-seed".to_owned())
    );
    let ttl = port
        .redis_ttl("seeded")
        .await
        .expect("the redis ttl")
        .expect("a ttl");
    assert!(ttl > Duration::ZERO && ttl <= Duration::from_secs(60));
    let _flag = redis
        .values
        .async_set_cache(Some("flag"), &true, None, false)
        .await
        .expect("the seeded flag");
    assert_eq!(port.redis_get("flag").await.expect("the redis read"), None);
}

#[tokio::test]
async fn session_hooks_routing_cache_redis_side_writes_tiers_separately() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let (redis, cache) = redis_ports(&fixture).await;
    let port = UsageSensitiveRoutingCache { cache };
    port.redis_set("written", "routed-write", Duration::from_secs(45))
        .await
        .expect("the redis set");
    assert_eq!(
        redis
            .async_get_cache("written")
            .await
            .expect("the raw read"),
        Some(CachedValue::Text("routed-write".to_owned()))
    );
    assert_eq!(
        port.redis_get("written").await.expect("the redis read"),
        Some("routed-write".to_owned())
    );
    let written = port
        .redis_ttl("written")
        .await
        .expect("the redis ttl")
        .expect("a ttl");
    assert!(written > Duration::ZERO && written <= Duration::from_secs(45));
    port.memory_set("local", "local-model", Duration::from_secs(30))
        .await;
    assert_eq!(
        port.memory_get("local").await,
        Some("local-model".to_owned())
    );
    assert_eq!(
        redis.async_get_cache("local").await.expect("the raw read"),
        None
    );
}

#[tokio::test]
async fn session_hooks_routing_cache_reports_closed_breaker() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let closed = redis_with(&fixture, Arc::new(ClosedGate)).await;
    let cache = memory_usage();
    cache.attach_redis_cache(Some(Arc::clone(&closed)), None);
    let port = UsageSensitiveRoutingCache { cache };
    assert!(port.redis_configured());
    let get_error = port.redis_get("key").await.expect_err("the closed breaker");
    assert!(matches!(get_error, RoutingCacheError::Redis(_)));
    let ttl_error = port.redis_ttl("key").await.expect_err("the closed breaker");
    assert!(matches!(ttl_error, RoutingCacheError::Redis(_)));
    let set_error = port
        .redis_set("key", "model", Duration::from_secs(30))
        .await
        .expect_err("the closed breaker");
    assert!(matches!(set_error, RoutingCacheError::Set(_)));
}

#[tokio::test]
async fn session_hooks_routing_cache_reports_selective_ttl_breaker() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let selective = redis_with(&fixture, Arc::new(TtlClosedGate)).await;
    let cache = memory_usage();
    cache.attach_redis_cache(Some(Arc::clone(&selective)), None);
    let port = UsageSensitiveRoutingCache {
        cache: Arc::clone(&cache),
    };
    port.redis_set("key", "model", Duration::from_secs(30))
        .await
        .expect("the set passes");
    assert_eq!(
        port.redis_get("key").await.expect("the get passes"),
        Some("model".to_owned())
    );
    let selective_ttl = port
        .redis_ttl("key")
        .await
        .expect_err("the closed ttl breaker");
    assert!(matches!(selective_ttl, RoutingCacheError::Redis(_)));
}

fn ports_for(router: &Arc<RouterHandle>) -> (HandleProviderResolution, HandleDeploymentSnapshot) {
    (
        HandleProviderResolution {
            router: Arc::clone(router),
        },
        HandleDeploymentSnapshot {
            router: Arc::clone(router),
        },
    )
}

#[test]
fn session_hooks_router_ports_empty_router_answers_missing() {
    let empty = Arc::new(RouterHandle::default());
    let (resolver, snapshot) = ports_for(&empty);
    let resolution = resolver
        .resolve("openai/gpt-4o-mini")
        .expect_err("the missing provider");
    assert!(matches!(
        resolution,
        ResolutionError::MissingProvider { model } if model == "openai/gpt-4o-mini"
    ));
    assert!(matches!(snapshot.model_list(), Ok(None)));
}

#[test]
fn session_hooks_router_ports_snapshot_mirrors_deployments() {
    let handle = router_handle();
    let (_resolver, snapshot) = ports_for(&handle);
    let rows = snapshot
        .model_list()
        .expect("the snapshot reads")
        .expect("the snapshot is present");
    let expected = vec![
        json(r#"{"model_name":"chat","litellm_params":{"model":"openai/gpt-4o-mini"}}"#),
        json(r#"{"model_name":"other","litellm_params":{"model":"openai/gpt-4o-mini"}}"#),
    ];
    assert_eq!(rows.as_ref(), expected.as_slice());
    let serialized = serde_json::to_string(rows.as_ref()).expect("the snapshot serializes");
    assert!(!serialized.contains("sk-secret-router-key"));
    assert!(!serialized.contains("api_key"));
}

#[test]
fn session_hooks_router_ports_resolution_mirrors_router() {
    let handle = router_handle();
    let (resolver, _snapshot) = ports_for(&handle);
    let native = resolver
        .resolve("openai/gpt-4o-mini")
        .expect("the native resolution");
    assert_eq!(native.model, "gpt-4o-mini");
    assert_eq!(native.provider.slug(), "openai");
    let missing = resolver
        .resolve("unknown-model")
        .expect_err("the missing provider");
    assert!(matches!(
        missing,
        ResolutionError::MissingProvider { model } if model == "unknown-model"
    ));
}

#[tokio::test]
async fn session_hooks_routing_ttl_error_keeps_local_override() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let selective = redis_with(&fixture, Arc::new(TtlClosedGate)).await;
    let cache = memory_usage();
    let hooks = attach_hooks(
        &cache,
        &selective,
        None,
        SensitiveRoutingSettings::default(),
    );
    let auth = auth_fields(&[]);
    route_session(&hooks, "one", "local-model", Some(&auth)).await;
    let key = routing_key("default", "one");
    let port = &hooks.sensitive_routing.handler.internal_usage_cache;
    port.redis_set(&key, "remote-model", Duration::from_secs(30))
        .await
        .expect("redis write");
    assert_eq!(
        port.redis_get(&key).await.expect("redis read").as_deref(),
        Some("remote-model")
    );
    let mut data = request(r#"{"litellm_session_id":"one"}"#);
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut data).await;
    assert_eq!(model_of(&data), Some("local-model"));
    assert_eq!(
        metadata_of(&data).get("sensitive_data_routing_original_model"),
        Some(&JsonValue::Null)
    );
    assert_memory_text(&cache, &key, "local-model").await;
}
