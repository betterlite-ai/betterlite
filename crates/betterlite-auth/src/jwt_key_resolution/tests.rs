#![cfg(test)]

use self::postgres::{Pg, SCHEMA};
use super::lookup::resolve_jwt_to_virtual_key;
use super::pending::{ADMIN_SENTINEL, NO_MAPPING_SENTINEL};
use super::ports::{LookupDependencies, Resolution};
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_lookup::jwt::jwt_key_mapping_cache_key;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::records::UnregisteredClientBehavior::{
    self, AutoRegister, FallbackTeamMapping, Reject,
};
mod cached;
mod postgres;
mod postgres_effects;
mod registration;
mod support;
use self::support::{
    TestCache, TestIdentity, cache_failure, document, events, exposed, failing_source,
    filtering_source, identity_failure, issuer, key, lookup_deps, mapping_row, recorded,
    scripted_source, settings,
};
fn cache_key(issuer: Option<&str>) -> String {
    jwt_key_mapping_cache_key("role", "admin", issuer)
}
fn assert_http(failure: AuthFailure, status: u16, detail: &str) {
    let AuthFailure::Http {
        detail: found,
        param,
        status_code,
        invalid_virtual_key,
    } = failure
    else {
        panic!("the policy answers an HTTP auth failure, got {failure:?}");
    };
    assert_eq!(status_code, status);
    assert_eq!(param, None);
    assert!(!invalid_virtual_key);
    assert_eq!(found, detail);
}
fn assert_fallback(resolution: &Resolution) {
    assert!(matches!(resolution, Resolution::Fallback));
}
fn issued_settings() -> Settings {
    let mut settings = settings(FallbackTeamMapping, Some("role"));
    settings.routing.issuers = Some(vec![issuer("https://idp", None, None)]);
    settings
}
async fn resolve_with(
    text: &str,
    deps: &LookupDependencies<'_>,
) -> Result<Resolution, Box<AuthFailure>> {
    let claims = document(text);
    resolve_jwt_to_virtual_key(&claims, deps).await
}
#[tokio::test]
async fn issuer_scoped_mapping() {
    let events = events();
    let settings = issued_settings();
    let cache = TestCache::new(&events);
    let identity = TestIdentity::with_key(&events, "hash-scoped", key("hash-scoped", None, None));
    let source = filtering_source(
        &events,
        vec![
            (
                mapping_row("https://idp", "role", "admin", "hash-scoped"),
                true,
            ),
            (mapping_row("", "role", "admin", "hash-global"), true),
        ],
    );
    let deps = LookupDependencies {
        settings: &settings,
        source: Some(&source),
        cache: &cache,
        identity: &identity,
    };
    let claims = r#"{"role":"admin","_litellm_jwt_issuer":"https://idp"}"#;
    let Resolution::Key(key) = resolve_with(claims, &deps).await.unwrap() else {
        panic!("the issuer-scoped row resolves");
    };
    assert_eq!(exposed(key.view.token.token.as_ref()), "hash-scoped");
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(Some("https://idp"))),
            "mapping find role admin issuer=https://idp active=true".to_owned(),
            format!(
                "cache set {} hash-scoped ttl 300",
                cache_key(Some("https://idp"))
            ),
            "identity resolve hash-scoped".to_owned(),
        ]
    );
}
#[tokio::test]
async fn inactive_mapping() {
    let events = events();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(
        &events,
        vec![(mapping_row("", "role", "admin", "hash-inactive"), false)],
    );
    let deps = LookupDependencies {
        settings: &settings,
        source: Some(&source),
        cache: &cache,
        identity: &identity,
    };
    assert_fallback(&resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!(
                "cache set {} {NO_MAPPING_SENTINEL} ttl 300",
                cache_key(None)
            ),
        ]
    );
}
async fn missing_claim_answer(
    behavior: UnregisteredClientBehavior,
) -> (Result<Resolution, Box<AuthFailure>>, Vec<String>) {
    let events = events();
    let settings = settings(behavior, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let deps = LookupDependencies {
        settings: &settings,
        source: None,
        cache: &cache,
        identity: &identity,
    };
    let answer = resolve_with(r#"{"sub":"user-1"}"#, &deps).await;
    (answer, recorded(&events))
}
#[tokio::test]
async fn missing_claim() {
    let (answer, events) = missing_claim_answer(FallbackTeamMapping).await;
    assert_fallback(&answer.unwrap());
    assert!(events.is_empty(), "a missing claim never reads the cache");
}
#[tokio::test]
async fn missing_claim_reject() {
    let (answer, events) = missing_claim_answer(Reject).await;
    assert_http(
        *answer.unwrap_err(),
        403,
        "JWT Key Mapping: Required claim 'role' is missing from the JWT. Access denied.",
    );
    assert!(events.is_empty(), "a missing claim never reads the cache");
}
#[tokio::test]
async fn missing_claim_auto_register() {
    let (answer, events) = missing_claim_answer(AutoRegister).await;
    assert_http(
        *answer.unwrap_err(),
        403,
        "JWT Key Mapping: Required claim 'role' is missing from the JWT. Access denied.",
    );
    assert!(events.is_empty(), "a missing claim never reads the cache");
}
#[tokio::test]
async fn missing_claim_null_value_is_missing() {
    let events = events();
    let settings = settings(Reject, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let deps = LookupDependencies {
        settings: &settings,
        source: None,
        cache: &cache,
        identity: &identity,
    };
    let answer = resolve_with(r#"{"role":null}"#, &deps).await;
    assert_http(
        *answer.unwrap_err(),
        403,
        "JWT Key Mapping: Required claim 'role' is missing from the JWT. Access denied.",
    );
}
#[tokio::test]
async fn fallback_team_mapping() {
    let events = events();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = LookupDependencies {
        settings: &settings,
        source: Some(&source),
        cache: &cache,
        identity: &identity,
    };
    assert_fallback(&resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
    // the miss is cached before the answer, so a repeat costs one cache read and no database query
    assert_fallback(&resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!(
                "cache set {} {NO_MAPPING_SENTINEL} ttl 300",
                cache_key(None)
            ),
            format!("cache get {}", cache_key(None)),
        ]
    );
}
#[tokio::test]
async fn disabled_claim_mapping() {
    let events = events();
    let settings = settings(AutoRegister, None);
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let deps = LookupDependencies {
        settings: &settings,
        source: None,
        cache: &cache,
        identity: &identity,
    };
    assert_fallback(&resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
    assert!(recorded(&events).is_empty());
}
#[tokio::test]
async fn issuer_nonstring_global() {
    let events = events();
    let mut settings = settings(FallbackTeamMapping, Some("role"));
    settings.routing.issuers = Some(vec![issuer(
        "https://idp",
        Some("issuer_role"),
        Some(Reject),
    )]);
    let cache = TestCache::new(&events);
    let identity = TestIdentity::with_key(&events, "hash-global", key("hash-global", None, None));
    let source = filtering_source(
        &events,
        vec![(mapping_row("", "role", "admin", "hash-global"), true)],
    );
    let deps = LookupDependencies {
        settings: &settings,
        source: Some(&source),
        cache: &cache,
        identity: &identity,
    };
    let claims = r#"{"role":"admin","_litellm_jwt_issuer":{"iss":"https://idp"}}"#;
    let Resolution::Key(key) = resolve_with(claims, &deps).await.unwrap() else {
        panic!("a non-string issuer is treated as no issuer");
    };
    assert_eq!(exposed(key.view.token.token.as_ref()), "hash-global");
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!("cache set {} hash-global ttl 300", cache_key(None)),
            "identity resolve hash-global".to_owned(),
        ]
    );
}
#[tokio::test]
async fn nested_claim_stringified() {
    let events = events();
    let settings = settings(AutoRegister, Some("context.role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = LookupDependencies {
        settings: &settings,
        source: Some(&source),
        cache: &cache,
        identity: &identity,
    };
    let answer = resolve_with(r#"{"context":{"role":false},"other":{"role":3.0}}"#, &deps)
        .await
        .unwrap();
    let Resolution::Pending(pending) = answer else {
        panic!("the claim is unmapped under AUTO_REGISTER");
    };
    assert_eq!(pending.claim_value, "False");
    assert_eq!(pending.cache_key, "jwt_key_mapping:context.role:False");
    assert_eq!(pending.claim_field, "context.role");
    // an empty string claim is present, so it maps to the empty claim value rather than missing
    let empty = resolve_with(r#"{"context":{"role":""}}"#, &deps)
        .await
        .unwrap();
    let Resolution::Pending(empty_pending) = empty else {
        panic!("an empty claim is present, not missing");
    };
    assert_eq!(empty_pending.claim_value, "");
    assert_eq!(empty_pending.cache_key, "jwt_key_mapping:context.role:");
}
async fn pending_claim_text(value: &str) -> String {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let claims = format!(r#"{{"role":{value}}}"#);
    let Resolution::Pending(pending) = resolve_with(&claims, &deps).await.unwrap() else {
        panic!("an unmapped claim under AUTO_REGISTER is pending");
    };
    pending.claim_value
}
#[tokio::test]
async fn claim_stringification() {
    assert_eq!(pending_claim_text("\"sk-1\"").await, "sk-1");
    assert_eq!(pending_claim_text("\"\"").await, "");
    assert_eq!(pending_claim_text("false").await, "False");
    assert_eq!(pending_claim_text("true").await, "True");
    assert_eq!(pending_claim_text("100").await, "100");
    assert_eq!(pending_claim_text("-7").await, "-7");
    assert_eq!(pending_claim_text("3.0").await, "3.0");
    assert_eq!(pending_claim_text("0.5").await, "0.5");
    assert_eq!(
        pending_claim_text(r#"[1, "a", true]"#).await,
        r#"[1,"a",true]"#
    );
    assert_eq!(pending_claim_text(r#"{"a":1}"#).await, r#"{"a":1}"#);
}
#[test]
fn managed_agent_mapping_denied() {
    assert_http(
        *super::lookup::managed_agent_denial(),
        403,
        "Managed agents require direct JWT authentication without virtual-key mapping",
    );
}
#[tokio::test]
async fn admin_sentinel_auto_register() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    cache.seed(&cache_key(None), ADMIN_SENTINEL);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    assert_fallback(&resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
    assert_eq!(
        recorded(&events),
        vec![format!("cache get {}", cache_key(None))]
    );
}
#[tokio::test]
async fn admin_sentinel_policy_changed() {
    let events = events();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let cache = TestCache::new(&events);
    cache.seed(&cache_key(None), ADMIN_SENTINEL);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    assert_fallback(&resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!(
                "cache set {} {NO_MAPPING_SENTINEL} ttl 300",
                cache_key(None)
            ),
        ]
    );
}
#[tokio::test]
async fn cached_miss_reject() {
    let events = events();
    let settings = settings(Reject, Some("role"));
    let cache = TestCache::new(&events);
    cache.seed(&cache_key(None), NO_MAPPING_SENTINEL);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let failure = resolve_with(r#"{"role":"admin"}"#, &deps)
        .await
        .unwrap_err();
    assert_http(
        *failure,
        403,
        "JWT Key Mapping: No registered mapping for role='admin'. Access denied.",
    );
    assert_eq!(
        recorded(&events),
        vec![format!("cache get {}", cache_key(None))]
    );
}
#[tokio::test]
async fn cached_miss_fallback() {
    let events = events();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let cache = TestCache::new(&events);
    cache.seed(&cache_key(None), NO_MAPPING_SENTINEL);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    assert_fallback(&resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
    assert_eq!(
        recorded(&events),
        vec![format!("cache get {}", cache_key(None))]
    );
}
#[tokio::test]
async fn cached_miss_auto_register() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    cache.seed(&cache_key(None), NO_MAPPING_SENTINEL);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let answer = resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap();
    let Resolution::Pending(pending) = answer else {
        panic!("the stale miss is evicted and registration is deferred");
    };
    assert_eq!(pending.claim_value, "admin");
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            format!("cache delete {}", cache_key(None)),
        ]
    );
}
#[tokio::test]
async fn cached_miss_auto_register_without_database() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    cache.seed(&cache_key(None), NO_MAPPING_SENTINEL);
    let identity = TestIdentity::new(&events);
    let deps = lookup_deps(&settings, None, &cache, &identity);
    let failure = resolve_with(r#"{"role":"admin"}"#, &deps)
        .await
        .unwrap_err();
    assert_http(*failure, 500, no_database_detail());
    assert_eq!(
        recorded(&events),
        vec![format!("cache get {}", cache_key(None))]
    );
}
fn no_database_detail() -> &'static str {
    "JWT Key Mapping: AUTO_REGISTER requires a database connection. Configure a database or change unregistered_jwt_client_behavior."
}
#[tokio::test]
async fn fresh_reject_caches_the_miss_before_denying() {
    let events = events();
    let settings = settings(Reject, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let failure = resolve_with(r#"{"role":"admin"}"#, &deps)
        .await
        .unwrap_err();
    assert_http(
        *failure,
        403,
        "JWT Key Mapping: No registered mapping for role='admin'. Access denied.",
    );
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!(
                "cache set {} {NO_MAPPING_SENTINEL} ttl 300",
                cache_key(None)
            ),
        ]
    );
}
#[tokio::test]
async fn fresh_pending_does_not_cache_a_miss() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let answer = resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap();
    assert!(matches!(answer, Resolution::Pending(_)));
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
        ]
    );
}
#[tokio::test]
async fn fresh_auto_register_without_database_is_500() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let deps = lookup_deps(&settings, None, &cache, &identity);
    let failure = resolve_with(r#"{"role":"admin"}"#, &deps)
        .await
        .unwrap_err();
    assert_http(*failure, 500, no_database_detail());
}
#[tokio::test]
async fn global_cache_hit() {
    let events = events();
    let settings = issued_settings();
    let cache = TestCache::new(&events);
    cache.seed(&cache_key(None), "hash-global");
    let identity = TestIdentity::with_key(&events, "hash-global", key("hash-global", None, None));
    let source = scripted_source(&events, vec![None]);
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let claims = r#"{"role":"admin","_litellm_jwt_issuer":"https://idp"}"#;
    let Resolution::Key(mapped) = resolve_with(claims, &deps).await.unwrap() else {
        panic!("the global cache entry answers without another query");
    };
    assert_eq!(exposed(mapped.view.token.token.as_ref()), "hash-global");
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(Some("https://idp"))),
            "mapping find role admin issuer=https://idp active=true".to_owned(),
            format!("cache get {}", cache_key(None)),
            "identity resolve hash-global".to_owned(),
        ]
    );
}
#[tokio::test]
async fn global_cache_miss_sentinel_queries_the_row() {
    let events = events();
    let settings = issued_settings();
    let cache = TestCache::new(&events);
    cache.seed(&cache_key(None), NO_MAPPING_SENTINEL);
    let identity = TestIdentity::with_key(&events, "hash-global", key("hash-global", None, None));
    let source = scripted_source(&events, vec![None, Some("hash-global")]);
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let claims = r#"{"role":"admin","_litellm_jwt_issuer":"https://idp"}"#;
    assert!(matches!(
        resolve_with(claims, &deps).await.unwrap(),
        Resolution::Key(_)
    ));
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(Some("https://idp"))),
            "mapping find role admin issuer=https://idp active=true".to_owned(),
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!("cache set {} hash-global ttl 300", cache_key(None)),
            "identity resolve hash-global".to_owned(),
        ]
    );
}
#[tokio::test]
async fn global_row_cached_separately() {
    let events = events();
    let settings = issued_settings();
    let cache = TestCache::new(&events);
    let identity = TestIdentity::with_key(&events, "hash-global", key("hash-global", None, None));
    let source = scripted_source(&events, vec![None, Some("hash-global")]);
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let claims = r#"{"role":"admin","_litellm_jwt_issuer":"https://idp"}"#;
    assert!(matches!(
        resolve_with(claims, &deps).await.unwrap(),
        Resolution::Key(_)
    ));
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(Some("https://idp"))),
            "mapping find role admin issuer=https://idp active=true".to_owned(),
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!("cache set {} hash-global ttl 300", cache_key(None)),
            "identity resolve hash-global".to_owned(),
        ]
    );
    assert!(
        !recorded(&events).contains(&format!(
            "cache set {} hash-global ttl 300",
            cache_key(Some("https://idp"))
        )),
        "a global result is never stored under the issuer key"
    );
}
#[tokio::test]
async fn mapped_key_resolution_never_bypasses_a_missing_key() {
    let events = events();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::failing(&events);
    let source = filtering_source(
        &events,
        vec![(mapping_row("", "role", "admin", "hash-gone"), true)],
    );
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let failure = resolve_with(r#"{"role":"admin"}"#, &deps)
        .await
        .unwrap_err();
    assert_eq!(*failure, identity_failure());
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!("cache set {} hash-gone ttl 300", cache_key(None)),
            "identity resolve hash-gone".to_owned(),
        ]
    );
}
#[tokio::test]
async fn mapping_read_failure_keeps_the_database_failure() {
    let events = events();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let cache = TestCache::new(&events);
    let identity = TestIdentity::new(&events);
    let source = failing_source(&events);
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let failure = resolve_with(r#"{"role":"admin"}"#, &deps)
        .await
        .unwrap_err();
    assert!(matches!(*failure, AuthFailure::Database(_)));
}
#[tokio::test]
async fn cache_write_failure_propagates() {
    let events = events();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let cache = TestCache::with_set_failure(&events);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let failure = resolve_with(r#"{"role":"admin"}"#, &deps)
        .await
        .unwrap_err();
    assert_eq!(*failure, cache_failure());
}
#[tokio::test]
async fn cache_delete_failure_propagates() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::with_delete_failure(&events);
    cache.seed(&cache_key(None), NO_MAPPING_SENTINEL);
    let identity = TestIdentity::new(&events);
    let source = filtering_source(&events, Vec::new());
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let failure = resolve_with(r#"{"role":"admin"}"#, &deps)
        .await
        .unwrap_err();
    assert_eq!(*failure, cache_failure());
}
#[tokio::test]
async fn postgres_pinned_rows() {
    let pg = Pg::start(postgres_effects::pinned_rows_schema()).await;
    let settings = settings(FallbackTeamMapping, Some("role"));
    let events = events();
    let cache = TestCache::new(&events);
    postgres_effects::pinned_rows(&pg, &settings, &events, &cache).await;
    pg.close().await;
}
#[tokio::test]
async fn postgres_failure_effects() {
    let pg = Pg::start(vec![SCHEMA.to_owned()]).await;
    let settings = settings(AutoRegister, Some("role"));
    let events = events();
    let cache = TestCache::new(&events);
    postgres_effects::failure_effects(&pg, &settings, &events, &cache).await;
    pg.close().await;
}
