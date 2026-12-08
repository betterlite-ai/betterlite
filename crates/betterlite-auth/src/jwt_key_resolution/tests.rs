#![cfg(test)]

use self::postgres::{Pg, PgIdentity, PgKeyCreator, PgMappingWrite, SCHEMA, hash_of};
use super::lookup::resolve_jwt_to_virtual_key;
use super::pending::{ADMIN_SENTINEL, NO_MAPPING_SENTINEL, PendingAutoRegister};
use super::ports::{LookupDependencies, RegistrationIdentity, Resolution};
use super::register::auto_register_jwt_mapping;
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_lookup::jwt::jwt_key_mapping_cache_key;
use betterlite_config::sections::jwt_settings::records::UnregisteredClientBehavior::{
    self, AutoRegister, FallbackTeamMapping, Reject,
};
mod cached;
mod postgres;
mod registration;
mod support;
use self::support::{
    TestCache, TestIdentity, cache_failure, capture_logs, document, events, exposed,
    failing_source, filtering_source, identity_failure, issuer, key, lookup_deps, mapping_row,
    recorded, registration_deps, scripted_source, settings,
};
fn cache_key(issuer: Option<&str>) -> String {
    jwt_key_mapping_cache_key("role", "admin", issuer)
}
fn assert_http(failure: Box<AuthFailure>, status: u16, detail: &str) {
    let denial = *failure;
    let AuthFailure::Http {
        detail: found,
        param,
        status_code,
        invalid_virtual_key,
    } = denial
    else {
        panic!("the policy answers an HTTP auth failure, got {denial:?}");
    };
    assert_eq!(status_code, status);
    assert_eq!(param, None);
    assert!(!invalid_virtual_key);
    assert_eq!(found, detail);
}
fn assert_fallback(resolution: Resolution) {
    assert!(matches!(resolution, Resolution::Fallback));
}
fn issued_settings() -> betterlite_config::sections::jwt_settings::Settings {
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
    assert_fallback(resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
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
    assert_fallback(answer.unwrap());
    assert!(events.is_empty(), "a missing claim never reads the cache");
}
#[tokio::test]
async fn missing_claim_reject() {
    let (answer, events) = missing_claim_answer(Reject).await;
    assert_http(
        answer.unwrap_err(),
        403,
        "JWT Key Mapping: Required claim 'role' is missing from the JWT. Access denied.",
    );
    assert!(events.is_empty(), "a missing claim never reads the cache");
}
#[tokio::test]
async fn missing_claim_auto_register() {
    let (answer, events) = missing_claim_answer(AutoRegister).await;
    assert_http(
        answer.unwrap_err(),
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
        answer.unwrap_err(),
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
    assert_fallback(resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
    // the miss is cached before the answer, so a repeat costs one cache read and no database query
    assert_fallback(resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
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
    assert_fallback(resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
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
        super::lookup::managed_agent_denial(),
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
    assert_fallback(resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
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
    assert_fallback(resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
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
        failure,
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
    assert_fallback(resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap());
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
    assert_http(failure, 500, no_database_detail());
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
        failure,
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
    assert_http(failure, 500, no_database_detail());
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
    let pg = Pg::start(vec![
        SCHEMA.to_owned(),
        r#"INSERT INTO "LiteLLM_JWTKeyMapping"
           (id, token, jwt_issuer, jwt_claim_name, jwt_claim_value, is_active, created_by, updated_by)
           VALUES
           ('scoped', 'hash-scoped', 'https://idp', 'role', 'admin', true, 'seed', 'seed'),
           ('global', 'hash-global', '', 'role', 'admin', true, 'seed', 'seed'),
           ('inactive', 'hash-inactive', 'https://other', 'role', 'admin', false, 'seed', 'seed')"#
            .to_owned(),
        r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id, team_id, org_id)
           VALUES ('hash-scoped', 'user-1', 'team-1', 'org-1')"#
            .to_owned(),
    ])
    .await;
    let source = pg.source();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let events = events();
    let cache = TestCache::new(&events);
    let scoped_identity =
        TestIdentity::with_key(&events, "hash-scoped", key("hash-scoped", None, None));
    let scoped_deps = lookup_deps(&settings, Some(&source), &cache, &scoped_identity);
    let scoped_claims = r#"{"role":"admin","_litellm_jwt_issuer":"https://idp"}"#;
    let Resolution::Key(scoped) = resolve_with(scoped_claims, &scoped_deps).await.unwrap() else {
        panic!("the issuer-scoped row wins over the global row");
    };
    assert_eq!(exposed(scoped.view.token.token.as_ref()), "hash-scoped");
    let global_identity =
        TestIdentity::with_key(&events, "hash-global", key("hash-global", None, None));
    let global_deps = lookup_deps(&settings, Some(&source), &cache, &global_identity);
    let other_claims = r#"{"role":"admin","_litellm_jwt_issuer":"https://other"}"#;
    let Resolution::Key(global) = resolve_with(other_claims, &global_deps).await.unwrap() else {
        panic!("an inactive scoped row is ignored and the global row answers");
    };
    assert_eq!(exposed(global.view.token.token.as_ref()), "hash-global");
    let Resolution::Key(cached) = resolve_with(other_claims, &global_deps).await.unwrap() else {
        panic!("the global row is cached under its own key");
    };
    assert_eq!(exposed(cached.view.token.token.as_ref()), "hash-global");
    let other_key = jwt_key_mapping_cache_key("role", "admin", Some("https://other"));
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
            format!("cache get {other_key}"),
            "mapping find role admin issuer=https://other active=true".to_owned(),
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!("cache set {} hash-global ttl 300", cache_key(None)),
            "identity resolve hash-global".to_owned(),
            format!("cache get {other_key}"),
            "mapping find role admin issuer=https://other active=true".to_owned(),
            format!("cache get {}", cache_key(None)),
            "identity resolve hash-global".to_owned(),
        ]
    );
    assert_eq!(
        pg.mapping_rows().await,
        vec![
            (
                "hash-global".to_owned(),
                String::new(),
                "role".to_owned(),
                "admin".to_owned(),
                true,
            ),
            (
                "hash-inactive".to_owned(),
                "https://other".to_owned(),
                "role".to_owned(),
                "admin".to_owned(),
                false,
            ),
            (
                "hash-scoped".to_owned(),
                "https://idp".to_owned(),
                "role".to_owned(),
                "admin".to_owned(),
                true,
            ),
        ]
    );
    assert_eq!(
        pg.count(r#"SELECT count(*)::bigint FROM "LiteLLM_VerificationToken""#)
            .await,
        1
    );
    pg.close().await;
}
#[tokio::test]
async fn postgres_failure_effects() {
    let pg = Pg::start(vec![SCHEMA.to_owned()]).await;
    let settings = settings(AutoRegister, Some("role"));
    let events = events();
    let cache = TestCache::new(&events);

    pg.execute(
        r#"CREATE FUNCTION reject_blocked_mapping() RETURNS trigger AS $$
           BEGIN
               IF NEW.jwt_claim_value = 'blocked' THEN
                   RAISE EXCEPTION 'mapping write refused';
               END IF;
               RETURN NEW;
           END
           $$ LANGUAGE plpgsql;
           CREATE TRIGGER reject_blocked BEFORE INSERT ON "LiteLLM_JWTKeyMapping"
           FOR EACH ROW EXECUTE FUNCTION reject_blocked_mapping();"#,
    )
    .await;
    let blocked = PendingAutoRegister {
        claim_field: "role".to_owned(),
        claim_value: "blocked".to_owned(),
        cache_key: jwt_key_mapping_cache_key("role", "blocked", Some("https://idp")),
        jwt_issuer: Some("https://idp".to_owned()),
    };
    let blocked_keys = PgKeyCreator {
        pool: pg.pool.clone(),
        plaintext: "sk-blocked".to_owned(),
    };
    let blocked_mappings = PgMappingWrite {
        pool: pg.pool.clone(),
    };
    let blocked_identity = PgIdentity {
        key: key("hash-blocked-winner", None, None),
    };
    let blocked_register = registration_deps(
        lookup_deps(&settings, None, &cache, &blocked_identity),
        &blocked_keys,
        &blocked_mappings,
    );
    let failure = auto_register_jwt_mapping(
        &blocked,
        &RegistrationIdentity::default(),
        &blocked_register,
    )
    .await
    .unwrap_err();
    let AuthFailure::Other { message, param } = *failure else {
        panic!("a rejected mapping insert is an auth error");
    };
    assert_eq!(param, None);
    assert!(
        message.contains("mapping write refused"),
        "the database error text survives: {message}"
    );
    let blocked_hash = hash_of("sk-blocked");
    assert_eq!(
        pg.count(&format!(
            r#"SELECT count(*)::bigint FROM "LiteLLM_VerificationToken" WHERE token = '{blocked_hash}'"#
        ))
        .await,
        1,
        "the key created before the mapping failure stays behind"
    );
    assert_eq!(
        pg.count(r#"SELECT count(*)::bigint FROM "LiteLLM_JWTKeyMapping""#)
            .await,
        0
    );
    assert!(recorded(&events).is_empty());
    pg.execute(
        r#"DROP TRIGGER reject_blocked ON "LiteLLM_JWTKeyMapping";
           DROP FUNCTION reject_blocked_mapping();"#,
    )
    .await;

    pg.execute(
        r#"INSERT INTO "LiteLLM_JWTKeyMapping"
           (id, token, jwt_issuer, jwt_claim_name, jwt_claim_value, is_active, created_by, updated_by)
           VALUES ('race-winner', 'hash-race-winner', 'https://idp', 'role', 'race', true, 'seed', 'seed');
           INSERT INTO "LiteLLM_VerificationToken" (token, user_id, team_id, org_id)
           VALUES ('hash-race-winner', 'user-1', 'team-1', 'org-1');"#,
    )
    .await;
    let source = pg.source();
    let race = PendingAutoRegister {
        claim_field: "role".to_owned(),
        claim_value: "race".to_owned(),
        cache_key: jwt_key_mapping_cache_key("role", "race", Some("https://idp")),
        jwt_issuer: Some("https://idp".to_owned()),
    };
    let race_keys = PgKeyCreator {
        pool: pg.pool.clone(),
        plaintext: "sk-race-orphan".to_owned(),
    };
    let race_mappings = PgMappingWrite {
        pool: pg.pool.clone(),
    };
    let race_identity = PgIdentity {
        key: key("hash-race-winner", None, None),
    };
    let race_register = registration_deps(
        lookup_deps(&settings, Some(&source), &cache, &race_identity),
        &race_keys,
        &race_mappings,
    );
    let race_registered =
        auto_register_jwt_mapping(&race, &RegistrationIdentity::default(), &race_register)
            .await
            .unwrap();
    assert_eq!(
        exposed(race_registered.view.token.token.as_ref()),
        "hash-race-winner"
    );
    let race_orphan = hash_of("sk-race-orphan");
    assert_eq!(
        pg.count(&format!(
            r#"SELECT count(*)::bigint FROM "LiteLLM_VerificationToken" WHERE token = '{race_orphan}'"#
        ))
        .await,
        0,
        "the losing key's row is deleted"
    );
    assert_eq!(
        pg.count(r#"SELECT count(*)::bigint FROM "LiteLLM_VerificationToken""#)
            .await,
        2,
        "the blocked key and the winner stay, the orphan is gone"
    );
    assert_eq!(
        recorded(&events),
        vec![format!(
            "cache set {} hash-race-winner ttl 300",
            race.cache_key
        )]
    );

    pg.execute(
        r#"INSERT INTO "LiteLLM_JWTKeyMapping"
           (id, token, jwt_issuer, jwt_claim_name, jwt_claim_value, is_active, created_by, updated_by)
           VALUES ('keep-winner', 'hash-keep-winner', 'https://idp', 'role', 'keep', true, 'seed', 'seed');
           INSERT INTO "LiteLLM_VerificationToken" (token, user_id, team_id, org_id)
           VALUES ('hash-keep-winner', 'user-1', 'team-1', 'org-1');"#,
    )
    .await;
    let keep_orphan = hash_of("sk-keep-orphan");
    pg.execute(&format!(
        r#"CREATE FUNCTION hold_orphan() RETURNS trigger AS $$
           BEGIN
               IF OLD.token = '{keep_orphan}' THEN
                   RAISE EXCEPTION 'delete refused';
               END IF;
               RETURN OLD;
           END
           $$ LANGUAGE plpgsql;
           CREATE TRIGGER hold_orphan BEFORE DELETE ON "LiteLLM_VerificationToken"
           FOR EACH ROW EXECUTE FUNCTION hold_orphan();"#
    ))
    .await;
    let keep = PendingAutoRegister {
        claim_field: "role".to_owned(),
        claim_value: "keep".to_owned(),
        cache_key: jwt_key_mapping_cache_key("role", "keep", Some("https://idp")),
        jwt_issuer: Some("https://idp".to_owned()),
    };
    let keep_keys = PgKeyCreator {
        pool: pg.pool.clone(),
        plaintext: "sk-keep-orphan".to_owned(),
    };
    let keep_mappings = PgMappingWrite {
        pool: pg.pool.clone(),
    };
    let keep_identity = PgIdentity {
        key: key("hash-keep-winner", None, None),
    };
    let (logs, _guard) = capture_logs();
    let keep_register = registration_deps(
        lookup_deps(&settings, Some(&source), &cache, &keep_identity),
        &keep_keys,
        &keep_mappings,
    );
    let keep_registered =
        auto_register_jwt_mapping(&keep, &RegistrationIdentity::default(), &keep_register)
            .await
            .unwrap();
    assert_eq!(
        exposed(keep_registered.view.token.token.as_ref()),
        "hash-keep-winner"
    );
    assert_eq!(
        pg.count(&format!(
            r#"SELECT count(*)::bigint FROM "LiteLLM_VerificationToken" WHERE token = '{keep_orphan}'"#
        ))
        .await,
        1,
        "a failed cleanup leaves the orphaned key row rather than failing the request"
    );
    let warnings = logs.warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("failed to delete orphaned key after race: "),
        "{}",
        warnings[0]
    );
    assert!(warnings[0].contains("delete refused"), "{}", warnings[0]);
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache set {} hash-race-winner ttl 300", race.cache_key),
            format!("cache set {} hash-keep-winner ttl 300", keep.cache_key),
        ]
    );
    pg.execute(
        r#"DROP TRIGGER hold_orphan ON "LiteLLM_VerificationToken";
           DROP FUNCTION hold_orphan();"#,
    )
    .await;
    pg.close().await;
}
