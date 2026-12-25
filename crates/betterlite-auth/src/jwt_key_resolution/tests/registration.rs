use betterlite_config::sections::jwt_settings::records::UnregisteredClientBehavior::{
    AutoRegister, FallbackTeamMapping,
};
use betterlite_db::key_user_writes::hash::hash_token;

use super::super::ports::{RegistrationIdentity, Resolution};
use super::super::register::{auto_register_jwt_mapping, resolve_or_register};
use super::{assert_http, cache_key, resolve_with};
use crate::auth_errors::conversion::AuthFailure;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::support::{
    Events, TestCache, TestIdentity, TestMappingWrite, cache_failure, capture_logs, document,
    events, exposed, filtering_source, key, key_creator, lookup_deps, mapping_row, pending,
    recorded, registration_deps, settings,
};

#[tokio::test]
async fn auto_register_after_policy() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    let source = filtering_source(&events, Vec::new());
    let plaintext = "sk-generated";
    let generated = hash_token(plaintext);
    let identity = TestIdentity::with_key(
        &events,
        &generated,
        key(&generated, Some("stale-org"), None),
    );
    let lookup = lookup_deps(&settings, Some(&source), &cache, &identity);
    let answer = resolve_with(r#"{"role":"admin"}"#, &lookup).await.unwrap();
    let Resolution::Pending(pending) = answer else {
        panic!("the unmapped claim defers registration");
    };
    let keys = key_creator(&events, plaintext);
    let mappings = TestMappingWrite::new(&events);
    let register = registration_deps(
        &lookup_deps(&settings, Some(&source), &cache, &identity),
        &keys,
        &mappings,
    );
    let registered = auto_register_jwt_mapping(&pending, &validated_identity(), &register)
        .await
        .unwrap();
    assert_registered_after_policy(&registered, &generated, &events);
}
fn validated_identity() -> RegistrationIdentity {
    RegistrationIdentity {
        team_id: Some("team-1".to_owned()),
        user_id: Some("user-1".to_owned()),
        org_id: Some("org-1".to_owned()),
        end_user_id: Some("end-9".to_owned()),
        agent_id: None,
    }
}
fn assert_registered_after_policy(registered: &UserAPIKeyAuth, generated: &str, events: &Events) {
    assert_eq!(exposed(registered.view.token.token.as_ref()), generated);
    assert_eq!(registered.view.token.org_id.as_deref(), Some("org-1"));
    assert_eq!(registered.view.end_user_id.as_deref(), Some("end-9"));
    assert_eq!(exposed(registered.extra.api_key.0.as_ref()), generated);
    assert_eq!(
        recorded(events),
        vec![
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            "key create team=team-1 user=user-1 org=org-1 agent=none metadata auto_registered=true jwt_claim_field=role jwt_claim_value=admin".to_owned(),
            format!("mapping create issuer= claim=role value=admin token={generated} created_by=auto_register updated_by=auto_register"),
            format!("cache set {} {generated} ttl 300", cache_key(None)),
            format!("identity resolve {generated}"),
        ]
    );
}

// the caller's two steps: a claim with a live mapping answers with its key and never registers
#[tokio::test]
async fn resolve_or_register_answers_the_mapped_claim() {
    let events = events();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let cache = TestCache::new(&events);
    let source = filtering_source(
        &events,
        vec![(mapping_row("", "role", "admin", "hash-mapped"), true)],
    );
    let identity = TestIdentity::with_key(&events, "hash-mapped", key("hash-mapped", None, None));
    let lookup = lookup_deps(&settings, Some(&source), &cache, &identity);
    let keys = key_creator(&events, "sk-generated");
    let mappings = TestMappingWrite::new(&events);
    let register = registration_deps(
        &lookup_deps(&settings, Some(&source), &cache, &identity),
        &keys,
        &mappings,
    );
    let claims = document(r#"{"role":"admin"}"#);
    let answer = resolve_or_register(
        &claims,
        &lookup,
        &register,
        &RegistrationIdentity::default(),
    )
    .await
    .unwrap();
    let mapped = answer.expect("the mapped claim resolves to its key");
    assert_eq!(exposed(mapped.view.token.token.as_ref()), "hash-mapped");
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            "mapping find role admin issuer= active=true".to_owned(),
            format!("cache set {} hash-mapped ttl 300", cache_key(None)),
            "identity resolve hash-mapped".to_owned(),
        ]
    );
}

#[tokio::test]
async fn registration_race() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    let source = filtering_source(
        &events,
        vec![(
            mapping_row("https://idp", "role", "admin", "hash-winner"),
            true,
        )],
    );
    let identity = TestIdentity::with_key(&events, "hash-winner", key("hash-winner", None, None));
    let keys = key_creator(&events, "sk-orphan");
    let orphan = hash_token("sk-orphan");
    let mappings = TestMappingWrite::unique_conflict(&events);
    let register = registration_deps(
        &lookup_deps(&settings, Some(&source), &cache, &identity),
        &keys,
        &mappings,
    );
    let registered =
        auto_register_jwt_mapping(&pending(), &RegistrationIdentity::default(), &register)
            .await
            .unwrap();
    assert_eq!(exposed(registered.view.token.token.as_ref()), "hash-winner");
    assert_eq!(
        recorded(&events),
        vec![
            "key create team=none user=none org=none agent=none metadata auto_registered=true jwt_claim_field=role jwt_claim_value=admin".to_owned(),
            format!("mapping create issuer=https://idp claim=role value=admin token={orphan} created_by=auto_register updated_by=auto_register"),
            format!("orphan delete {orphan}"),
            "mapping find role admin issuer=https://idp active=true".to_owned(),
            format!("cache set {} hash-winner ttl 300", pending().cache_key),
            "identity resolve hash-winner".to_owned(),
        ]
    );
}

#[tokio::test]
async fn registration_write_order() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    let source = filtering_source(&events, Vec::new());
    let plaintext = "sk-order";
    let generated = hash_token(plaintext);
    let identity = TestIdentity::with_key(&events, &generated, key(&generated, None, None));
    let keys = key_creator(&events, plaintext);
    let mappings = TestMappingWrite::new(&events);
    let register = registration_deps(
        &lookup_deps(&settings, Some(&source), &cache, &identity),
        &keys,
        &mappings,
    );
    auto_register_jwt_mapping(&pending(), &RegistrationIdentity::default(), &register)
        .await
        .unwrap();
    assert_eq!(
        recorded(&events),
        vec![
            "key create team=none user=none org=none agent=none metadata auto_registered=true jwt_claim_field=role jwt_claim_value=admin".to_owned(),
            format!("mapping create issuer=https://idp claim=role value=admin token={generated} created_by=auto_register updated_by=auto_register"),
            format!("cache set {} {generated} ttl 300", pending().cache_key),
            format!("identity resolve {generated}"),
        ]
    );
}

#[tokio::test]
async fn orphan_delete_warns() {
    let (logs, _guard) = capture_logs();
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    let source = filtering_source(
        &events,
        vec![(
            mapping_row("https://idp", "role", "admin", "hash-winner"),
            true,
        )],
    );
    let identity = TestIdentity::with_key(&events, "hash-winner", key("hash-winner", None, None));
    let keys = key_creator(&events, "sk-orphan");
    let mappings = TestMappingWrite::with_delete_failure(&events);
    let register = registration_deps(
        &lookup_deps(&settings, Some(&source), &cache, &identity),
        &keys,
        &mappings,
    );
    let registered =
        auto_register_jwt_mapping(&pending(), &RegistrationIdentity::default(), &register)
            .await
            .unwrap();
    assert_eq!(exposed(registered.view.token.token.as_ref()), "hash-winner");
    assert_eq!(
        logs.warnings(),
        vec![
            "WARN betterlite_auth::jwt_key_resolution::register JWT Key Mapping (auto_register): failed to delete orphaned key after race: delete refused".to_owned(),
        ]
    );
}

#[tokio::test]
async fn winner_disappeared() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    let source = filtering_source(&events, Vec::new());
    let identity = TestIdentity::new(&events);
    let keys = key_creator(&events, "sk-orphan");
    let orphan = hash_token("sk-orphan");
    let mappings = TestMappingWrite::unique_conflict(&events);
    let register = registration_deps(
        &lookup_deps(&settings, Some(&source), &cache, &identity),
        &keys,
        &mappings,
    );
    let failure =
        auto_register_jwt_mapping(&pending(), &RegistrationIdentity::default(), &register)
            .await
            .unwrap_err();
    assert_http(
        *failure,
        503,
        "JWT Key Mapping: AUTO_REGISTER race resolution failed: winner's mapping was concurrently removed. Retry the request.",
    );
    assert_eq!(
        recorded(&events),
        vec![
            "key create team=none user=none org=none agent=none metadata auto_registered=true jwt_claim_field=role jwt_claim_value=admin".to_owned(),
            format!("mapping create issuer=https://idp claim=role value=admin token={orphan} created_by=auto_register updated_by=auto_register"),
            format!("orphan delete {orphan}"),
            "mapping find role admin issuer=https://idp active=true".to_owned(),
        ]
    );
}

#[tokio::test]
async fn mapping_insert_failed_leaves_the_key() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::new(&events);
    let source = filtering_source(&events, Vec::new());
    let identity = TestIdentity::new(&events);
    let keys = key_creator(&events, "sk-orphan");
    let orphan = hash_token("sk-orphan");
    let mappings = TestMappingWrite::failing_create(&events, "insert failed");
    let register = registration_deps(
        &lookup_deps(&settings, Some(&source), &cache, &identity),
        &keys,
        &mappings,
    );
    let failure =
        auto_register_jwt_mapping(&pending(), &RegistrationIdentity::default(), &register)
            .await
            .unwrap_err();
    assert!(
        matches!(*failure, AuthFailure::Other { message, param: None } if message.as_str() == "insert failed")
    );
    assert_eq!(
        recorded(&events),
        vec![
            "key create team=none user=none org=none agent=none metadata auto_registered=true jwt_claim_field=role jwt_claim_value=admin".to_owned(),
            format!("mapping create issuer=https://idp claim=role value=admin token={orphan} created_by=auto_register updated_by=auto_register"),
        ]
    );
}

#[tokio::test]
async fn cache_write_failed_leaves_both_rows() {
    let events = events();
    let settings = settings(AutoRegister, Some("role"));
    let cache = TestCache::with_set_failure(&events);
    let source = filtering_source(&events, Vec::new());
    let identity = TestIdentity::new(&events);
    let keys = key_creator(&events, "sk-orphan");
    let orphan = hash_token("sk-orphan");
    let mappings = TestMappingWrite::new(&events);
    let register = registration_deps(
        &lookup_deps(&settings, Some(&source), &cache, &identity),
        &keys,
        &mappings,
    );
    let failure =
        auto_register_jwt_mapping(&pending(), &RegistrationIdentity::default(), &register)
            .await
            .unwrap_err();
    assert_eq!(*failure, cache_failure());
    assert_eq!(
        recorded(&events),
        vec![
            "key create team=none user=none org=none agent=none metadata auto_registered=true jwt_claim_field=role jwt_claim_value=admin".to_owned(),
            format!("mapping create issuer=https://idp claim=role value=admin token={orphan} created_by=auto_register updated_by=auto_register"),
            format!("cache set {} {orphan} ttl 300", pending().cache_key),
        ]
    );
}
