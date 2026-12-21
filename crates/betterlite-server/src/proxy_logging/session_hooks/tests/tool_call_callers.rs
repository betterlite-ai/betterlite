#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::master_key_admin::master_key_admin_auth;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_context::local_ttl_cache::dual::{DualLocalCache, Ttl};
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_MASTER_KEY_ALIAS;
use betterlite_models::key_digest::hashing::hash_token;
use secrecy::SecretString;

use super::super::fields::{SessionPrincipal, caller_tool_calls};
use super::support::{auth_fields, key_auth};

fn store() -> ToolCallStore {
    ToolCallStore::new(Arc::new(|| 0.0_f64)).expect("the tool call store builds")
}

fn scope_of(view: &DualLocalCache) -> (String, String) {
    let scope = view.scope.as_ref().expect("the caller view is scoped");
    (scope.authority.clone(), scope.principal.clone())
}

fn master_auth(secret: &str, admin: &str) -> UserAPIKeyAuth {
    let master = SecretString::from(secret.to_owned());
    master_key_admin_auth(&hash_token(secret), Some(&master), admin)
        .expect("the master key builds")
        .expect("the master key matches")
}

#[test]
fn tool_call_callers_scope_virtual_keys_by_their_digest() {
    let store = store();
    let auth = auth_fields(&[
        ("api_key", "sk-virtual-key"),
        ("user_id", "user-1"),
        ("team_id", "team-1"),
    ]);
    let view = caller_tool_calls(&store, false, Some(&auth));
    let principal = SessionPrincipal::from(&auth);
    let tenant = principal
        .tenant
        .as_deref()
        .expect("a virtual key has a digest");
    assert!(tenant.starts_with("key:"), "{tenant}");
    assert_eq!(scope_of(&view), (String::from("key"), tenant.to_owned()));
    assert_ne!(
        scope_of(&view),
        (String::from("user"), String::from("user-1"))
    );
    let same_key = auth_fields(&[("api_key", "sk-virtual-key"), ("user_id", "user-2")]);
    let same_view = caller_tool_calls(&store, false, Some(&same_key));
    assert_eq!(scope_of(&same_view), scope_of(&view));
    let other_key = caller_tool_calls(&store, false, Some(&key_auth("sk-other-key")));
    assert_ne!(scope_of(&other_key), scope_of(&view));
}

#[test]
fn tool_call_callers_scope_the_master_key_by_its_alias() {
    let store = store();
    let master = master_auth("master-secret", "admin");
    let view = caller_tool_calls(&store, true, Some(&master));
    assert_eq!(
        scope_of(&view),
        (
            String::from("key"),
            String::from(LITELLM_PROXY_MASTER_KEY_ALIAS),
        )
    );
    let other = master_auth("other-master", "other-admin");
    let other_view = caller_tool_calls(&store, true, Some(&other));
    assert_eq!(scope_of(&other_view), scope_of(&view));
}

#[test]
fn tool_call_callers_scope_keyless_user_with_and_without_master_key() {
    let store = store();
    let auth = auth_fields(&[("user_id", "user-1")]);
    let with_master = caller_tool_calls(&store, true, Some(&auth));
    let without_master = caller_tool_calls(&store, false, Some(&auth));
    let expected = (String::from("user"), String::from("user-1"));
    assert_eq!(scope_of(&with_master), expected);
    assert_eq!(scope_of(&without_master), expected);
    with_master.set("call_1", CacheValue::Integer(1), Ttl::Absent);
    assert_eq!(without_master.get("call_1"), Some(CacheValue::Integer(1)));
    let other_user = auth_fields(&[("user_id", "user-2")]);
    let other = caller_tool_calls(&store, false, Some(&other_user));
    assert_eq!(other.get("call_1"), None);
    let team_only = auth_fields(&[("team_id", "team-1")]);
    let team = caller_tool_calls(&store, false, Some(&team_only));
    assert_eq!(
        scope_of(&team),
        (String::from("team"), String::from("team-1"))
    );
}

#[test]
fn tool_call_callers_empty_auth_with_master_key_gets_an_empty_cache() {
    let store = store();
    let first = caller_tool_calls(&store, true, None);
    let second = caller_tool_calls(&store, true, Some(&auth_fields(&[])));
    assert!(first.scope.is_none());
    assert!(second.scope.is_none());
    assert!(!Arc::ptr_eq(&first.memory, &second.memory));
    first.set("call_1", CacheValue::Integer(1), Ttl::Absent);
    assert_eq!(first.get("call_1"), Some(CacheValue::Integer(1)));
    assert_eq!(second.get("call_1"), None);
}

#[test]
fn tool_call_callers_empty_auth_without_master_key_shares_one_cache() {
    let store = store();
    let first = caller_tool_calls(&store, false, None);
    let second = caller_tool_calls(&store, false, Some(&auth_fields(&[])));
    assert_eq!(scope_of(&first), (String::from("open"), String::new()));
    assert_eq!(scope_of(&second), (String::from("open"), String::new()));
    assert!(Arc::ptr_eq(&first.memory, &second.memory));
    first.set("call_1", CacheValue::Integer(1), Ttl::Absent);
    assert_eq!(second.get("call_1"), Some(CacheValue::Integer(1)));
    let user = auth_fields(&[("user_id", "user-1")]);
    let authenticated = caller_tool_calls(&store, false, Some(&user));
    assert_eq!(authenticated.get("call_1"), None);
}
