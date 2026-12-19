use std::borrow::Cow;

use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::master_key_admin::master_key_admin_auth;
use betterlite_auth::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};
use betterlite_auth::resolved_key::factories::{SystemPrincipal, system_principal};
use betterlite_auth::source_auth::source_identity;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_config::sections::sensitive_data_routing::Settings as SensitiveRoutingSettings;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_MASTER_KEY_ALIAS;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis_fixture::server::RedisFixture;
use rstest::rstest;
use secrecy::SecretString;

use super::super::fields::{SessionPrincipal, routing_key_id};
use super::support::{BUDGET_AGENT, auth_fields, environment, memory_usage, raw_set, redis_cache};
use super::{
    agent_hooks, assert_budget_rejected, assert_memory_text, attach_hooks, charge, model_of,
    pre_call_passes, route_session, routing_key, session_request,
};
use crate::guardrails::callback_caps::traits::ProxyCallback;

fn opaque_naive_auth() -> UserAPIKeyAuth {
    let mut auth = auth_fields(&[
        ("api_key", "sk-test"),
        ("user_id", "user-1"),
        ("team_id", "team-1"),
        ("org_id", "org-1"),
        ("agent_id", "agent-1"),
        ("budget_reset_at", "2026-06-01T12:00:00"),
    ]);
    {
        let identity = request_identity(&mut auth);
        let _previous_span = identity.parent_span.replace(ParentOtelSpan::Opaque);
    }
    auth
}

#[tokio::test]
async fn session_hooks_accept_opaque_span_and_naive_budget_reset() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let auth = opaque_naive_auth();
    let budget: &dyn ProxyCallback = hooks.session_budget.as_ref();
    let routing: &dyn ProxyCallback = hooks.sensitive_routing.as_ref();
    route_session(&hooks, "session-1", "routed-model", Some(&auth)).await;
    let mut routed = session_request("session-1");
    pre_call_passes(routing, &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("routed-model"));
    let mut allowed = session_request("session-1");
    pre_call_passes(budget, &auth, &mut allowed).await;
    charge(&hooks, "1.25", "session-1", "agent-1").await;
    assert_budget_rejected(
        &hooks,
        &auth,
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $1.2500, max_budget_per_session: $1.00.",
    )
    .await;
}

#[tokio::test]
async fn session_hooks_presented_credential_stays_out_of_debug_and_cache_keys() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let presented = "sk-presented-secret-credential";
    let secret = SecretString::from(presented.to_owned());
    let auth = constructed_identity(Some(&secret), None, None).expect("the constructed auth");
    let principal = SessionPrincipal::from(&auth);
    let digest = hash_token(&format!("sensitive-routing-key:{presented}"));
    let tenant = format!("key:{digest}");
    assert_eq!(principal.tenant.as_deref(), Some(tenant.as_str()));
    let debug = format!("{principal:?}");
    assert!(!debug.contains(presented));
    assert!(!debug.contains("sk-"));
    route_session(&hooks, "session-1", "routed-model", Some(&auth)).await;
    let key = format!("{{sensitive_route_v2:key:{digest}:session-1}}:model");
    assert_memory_text(&cache, &key, "routed-model").await;
    let mut routed = session_request("session-1");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("routed-model"));
    let keys = cache.in_memory_cache.ttl_entries().expect("the local keys");
    assert!(
        keys.iter()
            .any(|(stored, _)| stored.as_str() == key.as_str())
    );
    assert!(keys.iter().all(|(stored, _)| !stored.contains(presented)));
}

#[tokio::test]
async fn session_hooks_keyless_users_with_same_token_keep_separate_routes() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let token = "shared-token";
    let first = auth_fields(&[("token", token), ("user_id", "user-1")]);
    let second = auth_fields(&[("token", token), ("user_id", "user-2")]);
    route_session(&hooks, "session-1", "first-model", Some(&first)).await;
    let mut second_before = session_request("session-1");
    pre_call_passes(
        hooks.sensitive_routing.as_ref(),
        &second,
        &mut second_before,
    )
    .await;
    assert_eq!(model_of(&second_before), Some("gpt-4o"));
    route_session(&hooks, "session-1", "second-model", Some(&second)).await;
    let mut first_routed = session_request("session-1");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &first, &mut first_routed).await;
    assert_eq!(model_of(&first_routed), Some("first-model"));
    let mut second_routed = session_request("session-1");
    pre_call_passes(
        hooks.sensitive_routing.as_ref(),
        &second,
        &mut second_routed,
    )
    .await;
    assert_eq!(model_of(&second_routed), Some("second-model"));
    let first_key = routing_key("user:user-1", "session-1");
    let second_key = routing_key("user:user-2", "session-1");
    assert_memory_text(&cache, first_key.as_str(), "first-model").await;
    assert_memory_text(&cache, second_key.as_str(), "second-model").await;
    let keys = cache.in_memory_cache.ttl_entries().expect("the local keys");
    assert!(
        keys.iter()
            .any(|(stored, _)| stored.as_str() == first_key.as_str())
    );
    assert!(
        keys.iter()
            .any(|(stored, _)| stored.as_str() == second_key.as_str())
    );
    assert!(keys.iter().all(|(stored, _)| !stored.contains(token)));
}

#[tokio::test]
async fn session_hooks_opaque_key_stays_out_of_both_tiers() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let presented = "opaque-provider-credential";
    let secret = SecretString::from(presented.to_owned());
    let auth = constructed_identity(Some(&secret), None, None).expect("the constructed auth");
    let principal = SessionPrincipal::from(&auth);
    let digest = hash_token(&format!("sensitive-routing-key:{presented}"));
    let tenant = format!("key:{digest}");
    assert_eq!(principal.tenant.as_deref(), Some(tenant.as_str()));
    assert!(!format!("{principal:?}").contains(presented));
    route_session(&hooks, "one", "private", Some(&auth)).await;
    let expected = format!("{{sensitive_route_v2:key:{digest}:one}}:model");
    let plaintext = format!("{{sensitive_route:{presented}:one}}:model");
    assert_memory_text(&cache, &expected, "private").await;
    assert_eq!(cache.get_cache(&plaintext, true), None);
    assert_eq!(
        redis
            .async_get_cache(&plaintext)
            .await
            .expect("redis lookup"),
        None
    );
    assert_eq!(
        redis
            .async_get_cache(&expected)
            .await
            .expect("redis lookup"),
        Some(CachedValue::Text("private".to_owned()))
    );
    let mut routed = session_request("one");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("private"));
}

#[test]
fn session_hooks_keep_service_aliases_and_borrow_ordinary_claims() {
    let auth = auth_fields(&[("user_id", "alice"), ("team_id", "Ren\u{e9}")]);
    let principal = SessionPrincipal::from(&auth);
    let health = system_principal(&SystemPrincipal::HealthCheck).expect("health identity");
    assert_eq!(
        SessionPrincipal::from(&health).tenant.as_deref(),
        Some("litellm-internal-health-check")
    );
    assert!(matches!(principal.user_id, Some(Cow::Borrowed("alice"))));
    assert_eq!(principal.team_id.as_deref(), Some("Ren%C3%A9"));
    let cli = auth_fields(&[("api_key", "litellm-cli"), ("team_id", "litellm-cli")]);
    assert_eq!(
        SessionPrincipal::from(&cli).tenant.as_deref(),
        Some("litellm-cli")
    );
    let other = auth_fields(&[("api_key", "opaque"), ("team_id", "litellm-cli")]);
    assert_ne!(
        SessionPrincipal::from(&other).tenant.as_deref(),
        Some("litellm-cli")
    );
    let jobs = system_principal(&SystemPrincipal::Jobs).expect("jobs identity");
    assert_eq!(
        SessionPrincipal::from(&jobs).tenant.as_deref(),
        Some("litellm_internal_jobs")
    );
    let empty = auth_fields(&[("api_key", ""), ("user_id", "alice")]);
    assert_eq!(SessionPrincipal::from(&empty).tenant.as_deref(), None);
}

#[tokio::test]
async fn session_hooks_claim_separators_cannot_change_the_session_boundary() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let routing: &dyn ProxyCallback = hooks.sensitive_routing.as_ref();
    let first = auth_fields(&[("user_id", "alice:blue")]);
    let second = auth_fields(&[("user_id", "alice")]);
    let escaped = auth_fields(&[("user_id", "alice%3Ablue")]);
    route_session(&hooks, "s", "private", Some(&first)).await;
    let mut overlapping = session_request("blue:s");
    pre_call_passes(routing, &second, &mut overlapping).await;
    assert_eq!(model_of(&overlapping), Some("gpt-4o"));
    let mut literal = session_request("s");
    pre_call_passes(routing, &escaped, &mut literal).await;
    assert_eq!(model_of(&literal), Some("gpt-4o"));
    let mut own = session_request("s");
    pre_call_passes(routing, &first, &mut own).await;
    assert_eq!(model_of(&own), Some("private"));
    assert_memory_text(
        &cache,
        "{sensitive_route_v2:user:alice%3Ablue:s}:model",
        "private",
    )
    .await;
}

#[tokio::test]
async fn session_hooks_claim_separators_cannot_inject_another_claim() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let first = auth_fields(&[("user_id", "alice|team:blue"), ("org_id", "a:b")]);
    let second = auth_fields(&[("user_id", "alice"), ("team_id", "blue"), ("org_id", "a:b")]);
    route_session(&hooks, "s", "private", Some(&first)).await;
    let mut other = session_request("s");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &second, &mut other).await;
    assert_eq!(model_of(&other), Some("gpt-4o"));
    let key = "{sensitive_route_v2:user:alice%7Cteam%3Ablue|org:a%3Ab:s}:model";
    assert_memory_text(&cache, key, "private").await;
}

#[test]
fn session_hooks_only_trust_verified_key_digests() {
    let digest = hash_token("opaque-provider-credential");
    let literal = auth_fields(&[("api_key", &digest), ("via_virtual_key", "true")]);
    let principal = SessionPrincipal::from(&literal);
    assert!(!format!("{principal:?}").contains(digest.as_str()));
    assert_ne!(principal.tenant.as_deref(), Some(digest.as_str()));
    let mut trusted = source_identity(&literal);
    trusted.via_virtual_key = true;
    assert_eq!(
        routing_key_id(&literal, &trusted, &digest).as_ref(),
        digest.as_str()
    );
    let master = SecretString::from("opaque-provider-credential".to_owned());
    let verified = master_key_admin_auth(&digest, Some(&master), "admin")
        .expect("valid master auth")
        .expect("authenticated master");
    assert_eq!(
        SessionPrincipal::from(&verified).tenant.as_deref(),
        Some(LITELLM_PROXY_MASTER_KEY_ALIAS)
    );
    let impersonator = auth_fields(&[("api_key", LITELLM_PROXY_MASTER_KEY_ALIAS)]);
    assert_ne!(
        SessionPrincipal::from(&impersonator).tenant.as_deref(),
        Some(LITELLM_PROXY_MASTER_KEY_ALIAS)
    );
}

fn presented_auth(value: &str) -> UserAPIKeyAuth {
    let secret = SecretString::from(value.to_owned());
    constructed_identity(Some(&secret), None, None).expect("the presented credential")
}

#[tokio::test]
async fn session_hooks_opaque_and_literal_digest_have_independent_routes() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let routing: &dyn ProxyCallback = hooks.sensitive_routing.as_ref();
    let opaque = "opaque-provider-credential";
    let digest = hash_token(opaque);
    let first = presented_auth(opaque);
    let second = presented_auth(&digest);
    let principal = SessionPrincipal::from(&second);
    assert!(!format!("{principal:?}").contains(digest.as_str()));
    route_session(&hooks, "s", "first", Some(&first)).await;
    let mut before = session_request("s");
    pre_call_passes(routing, &second, &mut before).await;
    assert_eq!(model_of(&before), Some("gpt-4o"));
    route_session(&hooks, "s", "second", Some(&second)).await;
    let mut own = session_request("s");
    pre_call_passes(routing, &first, &mut own).await;
    assert_eq!(model_of(&own), Some("first"));
    let mut other = session_request("s");
    pre_call_passes(routing, &second, &mut other).await;
    assert_eq!(model_of(&other), Some("second"));
    let keys = cache.in_memory_cache.ttl_entries().expect("local keys");
    assert!(
        keys.iter()
            .all(|(stored, _)| !stored.contains(digest.as_str()))
    );
    let legacy = format!("{{sensitive_route:{digest}:s}}:model");
    assert_eq!(
        redis
            .async_get_cache(&legacy)
            .await
            .expect("legacy digest key"),
        None
    );
}

#[tokio::test]
async fn session_hooks_escaped_claims_leave_legacy_redis_entries_untouched() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let legacy = "{sensitive_route:user:alice%3Ablue:s}:model";
    raw_set(&fixture, legacy, r#""legacy""#).await;
    let auth = auth_fields(&[("user_id", "alice:blue")]);
    let routing: &dyn ProxyCallback = hooks.sensitive_routing.as_ref();
    let mut before = session_request("s");
    pre_call_passes(routing, &auth, &mut before).await;
    assert_eq!(model_of(&before), Some("gpt-4o"));
    route_session(&hooks, "s", "private", Some(&auth)).await;
    assert_eq!(
        redis.async_get_cache(legacy).await.expect("legacy route"),
        Some(CachedValue::Text("legacy".to_owned()))
    );
    let isolated = "{sensitive_route_v2:user:alice%3Ablue:s}:model";
    assert_memory_text(&cache, isolated, "private").await;
    assert_eq!(
        redis.async_get_cache(isolated).await.expect("new route"),
        Some(CachedValue::Text("private".to_owned()))
    );
    let fresh = attach_hooks(
        &memory_usage(),
        &redis,
        None,
        SensitiveRoutingSettings::default(),
    );
    let mut after = session_request("s");
    pre_call_passes(fresh.sensitive_routing.as_ref(), &auth, &mut after).await;
    assert_eq!(model_of(&after), Some("private"));
}

async fn assert_session_model(routing: &dyn ProxyCallback, auth: &UserAPIKeyAuth, expected: &str) {
    let mut data = session_request("s");
    pre_call_passes(routing, auth, &mut data).await;
    assert_eq!(model_of(&data), Some(expected));
}

#[rstest]
#[case::bare("opaque", "private")]
#[case::mixed_case("bEaReR opaque", "private")]
#[case::repeated_prefix("Bearer Bearer opaque", "gpt-4o")]
#[case::extra_space("Bearer  opaque", "gpt-4o")]
#[case::basic_scheme("Basic opaque", "gpt-4o")]
#[case::missing_space("Beareropaque", "gpt-4o")]
#[tokio::test]
async fn session_hooks_presented_credentials_strip_one_bearer_prefix(
    #[case] value: &str,
    #[case] expected: &str,
) {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let prefixed = presented_auth("Bearer opaque");
    route_session(&hooks, "s", "private", Some(&prefixed)).await;
    let auth = presented_auth(value);
    assert_session_model(hooks.sensitive_routing.as_ref(), &auth, expected).await;
}

#[test]
fn session_hooks_empty_bearer_credential_has_no_key_tenant() {
    let empty = presented_auth("Bearer ");
    assert_eq!(SessionPrincipal::from(&empty).tenant.as_deref(), None);
}

#[tokio::test]
async fn session_hooks_custom_auth_preserves_an_already_normalized_bearer_prefix() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let routing = hooks.sensitive_routing.as_ref();
    let single = auth_fields(&[("api_key", "Bearer opaque")]);
    let repeated = auth_fields(&[("api_key", "Bearer Bearer opaque")]);

    route_session(&hooks, "s", "single", Some(&single)).await;
    assert_session_model(routing, &repeated, "gpt-4o").await;
    route_session(&hooks, "s", "repeated", Some(&repeated)).await;
    assert_session_model(routing, &single, "single").await;
    assert_session_model(routing, &repeated, "repeated").await;

    let raw_single = presented_auth("Bearer opaque");
    let raw_repeated = presented_auth("Bearer Bearer opaque");
    assert_session_model(routing, &raw_single, "single").await;
    assert_session_model(routing, &raw_repeated, "repeated").await;
}

#[tokio::test]
async fn session_hooks_distinct_claims_never_share_the_ambiguous_litellm_route() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let legacy = "{sensitive_route:user:alice|team:blue:s}:model";
    raw_set(&fixture, legacy, r#""legacy""#).await;
    let embedded = auth_fields(&[("user_id", "alice|team:blue")]);
    let separate = auth_fields(&[("user_id", "alice"), ("team_id", "blue")]);
    let routing = hooks.sensitive_routing.as_ref();
    assert_session_model(routing, &embedded, "gpt-4o").await;
    route_session(&hooks, "s", "embedded-model", Some(&embedded)).await;
    assert_session_model(routing, &separate, "gpt-4o").await;
    route_session(&hooks, "s", "team-model", Some(&separate)).await;
    let embedded_key = "{sensitive_route_v2:user:alice%7Cteam%3Ablue:s}:model";
    let separate_key = "{sensitive_route_v2:user:alice|team:blue:s}:model";
    assert_memory_text(&cache, embedded_key, "embedded-model").await;
    assert_memory_text(&cache, separate_key, "team-model").await;
    assert_eq!(cache.get_cache(legacy, true), None);
    assert_eq!(
        redis.async_get_cache(legacy).await.expect("legacy route"),
        Some(CachedValue::Text("legacy".to_owned()))
    );
    let fresh = attach_hooks(
        &memory_usage(),
        &redis,
        None,
        SensitiveRoutingSettings::default(),
    );
    let reader = fresh.sensitive_routing.as_ref();
    assert_session_model(reader, &embedded, "embedded-model").await;
    assert_session_model(reader, &separate, "team-model").await;
}
