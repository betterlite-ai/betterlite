#![cfg(test)]
#![allow(
    clippy::shadow_unrelated,
    clippy::too_many_lines,
    reason = "each test walks one LiteLLM path end to end and rebinds a scenario as it moves to the next call"
)]

mod postgres_support;
mod support;

use std::collections::BTreeSet;
use std::error::Error as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::user_management::error::CreateError;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::jwt_settings;
use betterlite_config::sections::jwt_settings::records::{RoleMap, UserRole as ConfigRole};
use betterlite_config::sso_user_sync::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use serde_json::Number;
use tokio::sync::Barrier;
use tokio::time::timeout;

use super::identity::{SsoUserIdentity, build_sso_user_update_data, role_update, sso_user_alias};
use super::insert::SsoInsertError;
use super::membership::{add_missing_team_member, add_user_to_sso_teams};
use super::service::{SsoSync, SsoUserLookup};
use super::values::{SsoValuesError, apply_user_info_values, insert_values};
use support::{
    FakeAdder, FakeCache, FakeLookup, FakeWrites, TestFailure, TestRun, decimal, number_field,
    openid, params, row, string_field, user_info, values,
};

#[test]
fn alias_and_role_projection() {
    let identity = openid(Some(UserRole::ProxyAdmin), &[]);
    let custom = SsoUserIdentity::Custom(&identity);
    let data = build_sso_user_update_data(custom, Some("SSO@Example.COM"), None);
    assert_eq!(data.user_email, Some(Some("sso@example.com".to_owned())));
    assert_eq!(data.user_alias, Some(Some("Sso User".to_owned())));
    assert_eq!(data.user_role, Some(Some("proxy_admin".to_owned())));

    let kept = build_sso_user_update_data(custom, Some("sso@example.com"), Some("Known Alias"));
    assert_eq!(kept.user_alias, None);
    let filled = build_sso_user_update_data(custom, Some("sso@example.com"), Some(""));
    assert_eq!(filled.user_alias, Some(Some("Sso User".to_owned())));

    let mut same_as_id = openid(None, &[]);
    same_as_id.display_name = Some("  sso-1  ".to_owned());
    assert_eq!(
        sso_user_alias(SsoUserIdentity::Plain(&same_as_id)),
        Some("Sso User".to_owned())
    );
    same_as_id.display_name = None;
    same_as_id.first_name = Some("   ".to_owned());
    assert_eq!(
        sso_user_alias(SsoUserIdentity::Plain(&same_as_id)),
        Some("User".to_owned())
    );

    let plain = openid(Some(UserRole::OrgAdmin), &[]);
    let plain_data =
        build_sso_user_update_data(SsoUserIdentity::Plain(&plain), Some("a@b.c"), None);
    assert_eq!(plain_data.user_role, None);
}

#[test]
fn absent_identity_projection() {
    let data = build_sso_user_update_data(SsoUserIdentity::Absent, None, None);
    assert_eq!(data.user_email, Some(None));
    assert_eq!(data.user_alias, None);
    assert_eq!(data.user_role, None);
}

#[test]
fn role_update_writes_only_the_role() {
    let data = role_update("proxy_admin");
    assert_eq!(data.user_email, None);
    assert_eq!(data.user_alias, None);
    assert_eq!(data.user_role, Some(Some("proxy_admin".to_owned())));
}

#[tokio::test]
async fn lookup_impl_reads_the_cached_user() {
    let lookup = support::user_lookup(Some(row("sso-1")));
    let found = SsoUserLookup::find_user(&lookup, Some("sso-1"), None).await;
    assert_eq!(found.expect("the cached user").user_id, "sso-1");
}

#[tokio::test]
async fn lookup_impl_treats_a_missing_database_as_no_user() {
    let lookup = support::user_lookup(None);
    let found = SsoUserLookup::find_user(&lookup, Some("sso-1"), None).await;
    assert!(found.is_none());
}

#[tokio::test]
async fn lookup_order_uses_alternate_then_identity_id() {
    let settings = Settings::default();
    let mut alternate = row("alternate-user");
    alternate.user_alias = Some("Old Alias".to_owned());
    alternate.user_role = Some("internal_user".to_owned());
    alternate.teams = vec!["team-a".to_owned()];
    let mut lookup = FakeLookup::default();
    lookup.users.insert("alternate-user".to_owned(), alternate);
    let writes = FakeWrites::default();
    let cache = FakeCache::default();
    let adder = FakeAdder::default();
    let sync = SsoSync {
        settings: &settings,
        jwt: None,
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    let effects = TestRun::default();
    let identity = openid(Some(UserRole::InternalUserViewer), &["team-a", "team-b"]);
    let found = user_info(
        &sync,
        &effects,
        SsoUserIdentity::Custom(&identity),
        Some("alternate-user"),
        Some(values(Some("internal_user_viewer"), None)),
    )
    .await;
    assert_eq!(
        lookup.calls.lock().unwrap().as_slice(),
        &[(
            Some("alternate-user".to_owned()),
            Some("sso@example.com".to_owned())
        )]
    );
    {
        let calls = writes.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "alternate-user");
        assert_eq!(
            calls[0].1.user_email,
            Some(Some("sso@example.com".to_owned()))
        );
        assert_eq!(calls[0].1.user_alias, None);
        assert_eq!(
            calls[0].1.user_role,
            Some(Some("internal_user_viewer".to_owned()))
        );
    };
    let stored = found.user.expect("the stored user");
    assert_eq!(stored.user_role.as_deref(), Some("internal_user"));
    assert_eq!(
        adder.calls.lock().unwrap().as_slice(),
        &[("proxy_admin".to_owned(), "team-b".to_owned())]
    );

    let mut lookup = FakeLookup::default();
    lookup.users.insert("sso-1".to_owned(), row("sso-1"));
    let sync = SsoSync {
        settings: &settings,
        jwt: None,
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    let found = user_info(
        &sync,
        &effects,
        SsoUserIdentity::Custom(&identity),
        Some("missing-alt"),
        Some(values(None, None)),
    )
    .await;
    assert_eq!(lookup.calls.lock().unwrap().len(), 2);
    assert_eq!(found.user.expect("the identity row").user_id, "sso-1");
}

#[tokio::test]
async fn update_failure_keeps_the_stored_user() {
    let settings = Settings::default();
    let mut lookup = FakeLookup::default();
    lookup.users.insert("sso-1".to_owned(), row("sso-1"));
    let writes = FakeWrites {
        calls: Mutex::new(Vec::new()),
        fail: true,
        order: Arc::new(Mutex::new(Vec::new())),
    };
    let cache = FakeCache::default();
    let adder = FakeAdder::default();
    let sync = SsoSync {
        settings: &settings,
        jwt: None,
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    let effects = TestRun::default();
    let identity = openid(None, &[]);
    let found = user_info(
        &sync,
        &effects,
        SsoUserIdentity::Plain(&identity),
        None,
        Some(values(None, None)),
    )
    .await;
    assert!(found.user.is_some());
    assert_eq!(*effects.generate_calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn insert_failure_keeps_the_values_and_skips_membership() {
    let settings = Settings {
        default_internal_user_params: Some(params(vec![(
            "models",
            JsonData::String("gpt-4o".to_owned()),
        )])),
        max_internal_user_budget: None,
        internal_user_budget_duration: None,
        proxy_admin_id: None,
    };
    let lookup = FakeLookup::default();
    let writes = FakeWrites::default();
    let cache = FakeCache::default();
    let adder = FakeAdder::default();
    let sync = SsoSync {
        settings: &settings,
        jwt: None,
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    let effects = TestRun::default();
    let identity = openid(Some(UserRole::InternalUser), &["team-a"]);
    let carried = values(Some("internal_user"), Some(decimal("5")));
    let found = user_info(
        &sync,
        &effects,
        SsoUserIdentity::Custom(&identity),
        None,
        Some(carried),
    )
    .await;
    assert!(found.user.is_none());
    let kept = found.values.expect("the values survive the failed insert");
    assert_eq!(kept.user_role.as_deref(), Some("internal_user"));
    assert_eq!(kept.max_budget, Some(decimal("5")));
    assert!(writes.calls.lock().unwrap().is_empty());
    assert!(adder.calls.lock().unwrap().is_empty());
    assert_eq!(*effects.generate_calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn insert_through_get_user_info_returns_the_created_user() {
    let settings = Settings::default();
    let lookup = FakeLookup::default();
    let writes = FakeWrites::default();
    let cache = FakeCache::default();
    let adder = FakeAdder::default();
    let sync = SsoSync {
        settings: &settings,
        jwt: None,
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    let effects = TestRun::default();
    let identity = openid(Some(UserRole::InternalUser), &["team-a"]);
    let found = user_info(
        &sync,
        &effects,
        SsoUserIdentity::Custom(&identity),
        None,
        Some(values(Some("internal_user"), None)),
    )
    .await;
    assert_eq!(
        found.user.expect("the created user").user_id,
        "created-user"
    );
    assert_eq!(
        found
            .values
            .expect("the merged values")
            .user_role
            .as_deref(),
        Some("internal_user")
    );
    assert_eq!(*effects.generate_calls.lock().unwrap(), 1);
    assert!(writes.calls.lock().unwrap().is_empty());
    assert_eq!(
        adder.calls.lock().unwrap().as_slice(),
        &[("proxy_admin".to_owned(), "team-a".to_owned())]
    );
}

#[tokio::test]
async fn insert_overlays_defaults_and_preserves_roles() {
    let settings = Settings {
        default_internal_user_params: Some(params(vec![
            (
                "max_budget",
                JsonData::Number(Number::from_f64(10.0).unwrap()),
            ),
            ("budget_duration", JsonData::String("30d".to_owned())),
            (
                "models",
                JsonData::Array(vec![JsonData::String("gpt-4o".to_owned())]),
            ),
        ])),
        max_internal_user_budget: None,
        internal_user_budget_duration: None,
        proxy_admin_id: None,
    };
    let effects = TestRun::default();
    let identity = openid(Some(UserRole::InternalUserViewer), &[]);
    let mut carried = values(Some("internal_user_viewer"), Some(decimal("5")));
    carried.budget_duration = Some("7d".to_owned());
    carried.models = vec![JsonData::String("mine".to_owned())];
    let outcome = support::insert(
        &effects,
        SsoUserIdentity::Custom(&identity),
        Some(&carried),
        &settings,
    )
    .await
    .expect("the created user");
    assert_eq!(outcome.user.expect("the row").user_id, "created-user");
    let merged = outcome.values.expect("the merged values");
    assert_eq!(merged.max_budget, Some(decimal("10")));
    assert_eq!(merged.budget_duration.as_deref(), Some("30d"));
    assert_eq!(merged.models, vec![JsonData::String("gpt-4o".to_owned())]);

    let sent = effects.sent.lock().unwrap();
    assert_eq!(string_field(&sent, "table_name"), Some("user"));
    assert!(!sent.contains_key("auto_create_key"));
    assert_eq!(string_field(&sent, "sso_user_id"), Some("sso-1"));
    assert_eq!(
        string_field(&sent, "user_role"),
        Some("internal_user_viewer")
    );
    assert_eq!(string_field(&sent, "user_email"), Some("sso@example.com"));
    assert_eq!(string_field(&sent, "user_alias"), Some("Sso User"));
    assert_eq!(string_field(&sent, "budget_duration"), Some("30d"));
    assert_eq!(number_field(&sent, "max_budget"), Some(10.0_f64));
    assert_eq!(
        sent.get("models"),
        Some(&JsonData::Array(vec![JsonData::String(
            "gpt-4o".to_owned()
        )]))
    );
    match sent.get("metadata") {
        Some(JsonData::Object(metadata)) => assert_eq!(
            metadata.get("auth_provider"),
            Some(&JsonData::String("okta".to_owned()))
        ),
        _ => panic!("the provider metadata"),
    }
}

#[tokio::test]
async fn insert_internal_user_inherits_budget_and_viewer_fallback() {
    let settings = Settings {
        default_internal_user_params: None,
        max_internal_user_budget: Some(Number::from_f64(12.5).unwrap()),
        internal_user_budget_duration: Some("1d".to_owned()),
        proxy_admin_id: None,
    };
    let effects = TestRun::default();
    let identity = openid(None, &[]);
    let carried = values(Some("internal_user"), None);
    support::insert(
        &effects,
        SsoUserIdentity::Plain(&identity),
        Some(&carried),
        &settings,
    )
    .await
    .expect("the internal user");
    {
        let sent = effects.sent.lock().unwrap();
        assert_eq!(string_field(&sent, "user_role"), Some("internal_user"));
        assert_eq!(number_field(&sent, "max_budget"), Some(12.5_f64));
        assert_eq!(string_field(&sent, "budget_duration"), Some("1d"));
    };

    let fallback = TestRun::default();
    support::insert(
        &fallback,
        SsoUserIdentity::Plain(&identity),
        Some(&values(None, None)),
        &Settings::default(),
    )
    .await
    .expect("the viewer fallback");
    assert_eq!(
        string_field(&fallback.sent.lock().unwrap(), "user_role"),
        Some("internal_user_viewer")
    );
}

#[tokio::test]
async fn insert_overlays_identity_defaults() {
    let settings = Settings {
        default_internal_user_params: Some(params(vec![
            ("user_id", JsonData::String("default-user".to_owned())),
            (
                "user_email",
                JsonData::String("Default@Example.COM".to_owned()),
            ),
        ])),
        max_internal_user_budget: None,
        internal_user_budget_duration: None,
        proxy_admin_id: None,
    };
    let effects = TestRun::default();
    let identity = openid(None, &[]);
    let outcome = support::insert(
        &effects,
        SsoUserIdentity::Plain(&identity),
        Some(&values(None, None)),
        &settings,
    )
    .await
    .expect("the defaulted identity");
    let merged = outcome.values.expect("the merged values");
    assert_eq!(merged.user_id, "default-user");
    assert_eq!(merged.user_email.as_deref(), Some("Default@Example.COM"));
    let sent = effects.sent.lock().unwrap();
    assert_eq!(string_field(&sent, "sso_user_id"), Some("default-user"));
    assert_eq!(
        string_field(&sent, "user_email"),
        Some("default@example.com")
    );
}

#[tokio::test]
async fn insert_reports_missing_or_rejected_values() {
    let bad_defaults = Settings {
        default_internal_user_params: Some(params(vec![(
            "models",
            JsonData::String("gpt-4o".to_owned()),
        )])),
        max_internal_user_budget: None,
        internal_user_budget_duration: None,
        proxy_admin_id: None,
    };
    let effects = TestRun::default();
    let identity = openid(None, &[]);
    let carried = values(Some("internal_user_viewer"), None);
    let invalid = support::insert(
        &effects,
        SsoUserIdentity::Plain(&identity),
        Some(&carried),
        &bad_defaults,
    )
    .await
    .expect_err("the malformed defaults");
    assert!(matches!(
        &invalid.error,
        SsoInsertError::Values(SsoValuesError::NotModels { .. })
    ));
    assert!(invalid.values.is_some());

    let rejected = support::insert(
        &effects,
        SsoUserIdentity::Plain(&identity),
        Some(&values(Some("org_admin"), None)),
        &Settings::default(),
    )
    .await
    .expect_err("the rejected role");
    assert!(matches!(&rejected.error, SsoInsertError::Role { .. }));
    assert_eq!(
        rejected
            .values
            .as_ref()
            .expect("the carried values")
            .user_role
            .as_deref(),
        Some("org_admin")
    );

    let missing = support::insert(
        &effects,
        SsoUserIdentity::Plain(&identity),
        None,
        &Settings::default(),
    )
    .await
    .expect_err("the missing values");
    assert!(matches!(&missing.error, SsoInsertError::MissingValues));

    let absent = support::insert(
        &effects,
        SsoUserIdentity::Absent,
        Some(&carried),
        &Settings::default(),
    )
    .await
    .expect_err("the absent identity");
    assert!(matches!(&absent.error, SsoInsertError::MissingIdentity));
    assert_eq!(*effects.generate_calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn insert_preserves_the_typed_creation_error_as_its_source() {
    let effects = TestRun {
        sent: Mutex::default(),
        generate_calls: Mutex::new(0),
        duplicate: None,
        fail_generation: true,
    };
    let identity = openid(None, &[]);
    let failure = support::insert(
        &effects,
        SsoUserIdentity::Plain(&identity),
        Some(&values(Some("internal_user_viewer"), None)),
        &Settings::default(),
    )
    .await
    .expect_err("the injected user generation failure");

    assert!(matches!(
        &failure.error,
        SsoInsertError::Create(CreateError::Effect(TestFailure))
    ));
    assert!(failure.error.source().is_some());
}

#[test]
fn apply_prefers_valid_sso_role_and_db_models() {
    let mut user = row("db-user");
    user.user_role = Some("internal_user_viewer".to_owned());
    user.models = vec![JsonData::String("gpt-4o".to_owned())];
    let mut carried = values(Some("proxy_admin"), None);
    carried.models = vec![JsonData::String("mine".to_owned())];
    let merged = apply_user_info_values(Some(&user), Some(carried)).expect("the values");
    assert_eq!(merged.user_id, "db-user");
    assert_eq!(merged.user_role.as_deref(), Some("proxy_admin"));
    assert_eq!(merged.models, vec![JsonData::String("gpt-4o".to_owned())]);
}

#[test]
fn apply_falls_back_to_db_role_then_viewer() {
    let mut user = row("db-user");
    user.user_role = Some("internal_user".to_owned());
    let mut carried = values(Some("agency_admin"), None);
    carried.models = vec![JsonData::String("mine".to_owned())];
    let merged = apply_user_info_values(Some(&user), Some(carried)).expect("the values");
    assert_eq!(merged.user_role.as_deref(), Some("internal_user"));
    assert_eq!(merged.models, vec![JsonData::String("mine".to_owned())]);

    let viewer =
        apply_user_info_values(None, Some(values(None, None))).expect("the viewer fallback");
    assert_eq!(viewer.user_role.as_deref(), Some("internal_user_viewer"));
    assert_eq!(viewer.user_id, "sso-1");
    assert!(apply_user_info_values(None, None).is_none());
}

#[tokio::test]
async fn membership_ignores_plain_and_absent_users() {
    let adder = FakeAdder::default();
    let stored = row("sso-1");
    let identity = openid(None, &["team-a"]);
    add_user_to_sso_teams(&adder, SsoUserIdentity::Plain(&identity), Some(&stored)).await;
    add_user_to_sso_teams(&adder, SsoUserIdentity::Custom(&identity), None).await;
    assert!(adder.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn membership_adds_missing_teams_concurrently() {
    let adder = FakeAdder {
        calls: Mutex::new(Vec::new()),
        failing: BTreeSet::new(),
        barrier: Some(Arc::new(Barrier::new(2))),
    };
    let teams = vec!["team-a".to_owned(), "team-b".to_owned()];
    let joined = timeout(
        Duration::from_secs(5),
        add_missing_team_member(&adder, "sso-1", &[], &teams),
    )
    .await;
    joined.expect("both team additions finish");
    let called: BTreeSet<String> = adder
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_, team_id)| team_id.clone())
        .collect();
    assert_eq!(
        called,
        BTreeSet::from(["team-a".to_owned(), "team-b".to_owned()])
    );
}

#[tokio::test]
async fn membership_failure_does_not_stop_other_teams() {
    let adder = FakeAdder {
        calls: Mutex::new(Vec::new()),
        failing: BTreeSet::from(["team-b".to_owned()]),
        barrier: None,
    };
    let present = vec!["team-a".to_owned()];
    let sso = vec![
        "team-a".to_owned(),
        "team-b".to_owned(),
        "team-c".to_owned(),
    ];
    add_missing_team_member(&adder, "sso-1", &present, &sso).await;
    let called: BTreeSet<String> = adder
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_, team_id)| team_id.clone())
        .collect();
    assert_eq!(
        called,
        BTreeSet::from(["team-b".to_owned(), "team-c".to_owned()])
    );
}

fn jwt_settings_with(sync: bool, map: Option<Vec<RoleMap>>) -> jwt_settings::Settings {
    let mut settings = jwt_settings::Settings::default();
    settings.sync.sync_user_role_and_teams = sync;
    settings.sync.jwt_litellm_role_map = map;
    settings.rbac.roles_jwt_field = Some("roles".to_owned());
    settings
}

fn role_map() -> Vec<RoleMap> {
    vec![RoleMap {
        jwt_role: "sso-admins".to_owned(),
        litellm_role: ConfigRole::InternalUser,
    }]
}

#[tokio::test]
async fn jwt_role_map_updates_values_then_db_then_cache() {
    let settings = Settings::default();
    let jwt = jwt_settings_with(true, Some(role_map()));
    let lookup = FakeLookup::default();
    let order = Arc::new(Mutex::new(Vec::new()));
    let writes = FakeWrites {
        calls: Mutex::new(Vec::new()),
        fail: false,
        order: Arc::clone(&order),
    };
    let cache = FakeCache {
        cached: None,
        writes: Mutex::new(Vec::new()),
        order: Arc::clone(&order),
    };
    let adder = FakeAdder::default();
    let sync = SsoSync {
        settings: &settings,
        jwt: Some(&jwt),
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    let claims: TypedValue =
        serde_json::from_str(r#"{"roles": ["sso-admins"]}"#).expect("the claims");
    let mut user = row("db-user");
    user.user_role = Some("internal_user_viewer".to_owned());
    let mut carried = values(Some("proxy_admin"), None);
    sync.sync_role_from_jwt_map(Some(&claims), Some(&mut user), Some(&mut carried))
        .await
        .expect("the mapped role");
    assert_eq!(carried.user_role.as_deref(), Some("internal_user"));
    assert_eq!(user.user_role.as_deref(), Some("internal_user"));
    let calls = writes.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "db-user");
    assert_eq!(calls[0].1, role_update("internal_user"));
    assert_eq!(
        cache.writes.lock().unwrap().as_slice(),
        &[("db-user".to_owned(), 60.0_f64)]
    );
    assert_eq!(order.lock().unwrap().as_slice(), &["write", "cache"]);
}

#[tokio::test]
async fn jwt_role_map_respects_gates_and_equal_roles() {
    let settings = Settings::default();
    let lookup = FakeLookup::default();
    let writes = FakeWrites::default();
    let cache = FakeCache::default();
    let adder = FakeAdder::default();
    let claims: TypedValue =
        serde_json::from_str(r#"{"roles": ["sso-admins"]}"#).expect("the claims");

    let unsynced = jwt_settings_with(false, Some(role_map()));
    let sync = SsoSync {
        settings: &settings,
        jwt: Some(&unsynced),
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    let mut user = row("db-user");
    let mut carried = values(Some("proxy_admin"), None);
    sync.sync_role_from_jwt_map(Some(&claims), Some(&mut user), Some(&mut carried))
        .await
        .expect("the disabled sync");
    assert_eq!(carried.user_role.as_deref(), Some("proxy_admin"));
    assert!(writes.calls.lock().unwrap().is_empty());

    let unmapped = jwt_settings_with(true, None);
    let sync = SsoSync {
        settings: &settings,
        jwt: Some(&unmapped),
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    sync.sync_role_from_jwt_map(Some(&claims), Some(&mut user), Some(&mut carried))
        .await
        .expect("the disabled mapping");
    assert_eq!(carried.user_role.as_deref(), Some("proxy_admin"));

    let mapped = jwt_settings_with(true, Some(role_map()));
    let sync = SsoSync {
        settings: &settings,
        jwt: Some(&mapped),
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    user.user_role = Some("internal_user".to_owned());
    let mut equal = values(Some("proxy_admin"), None);
    sync.sync_role_from_jwt_map(Some(&claims), Some(&mut user), Some(&mut equal))
        .await
        .expect("the equal role");
    assert_eq!(equal.user_role.as_deref(), Some("internal_user"));
    assert!(writes.calls.lock().unwrap().is_empty());
    assert!(cache.writes.lock().unwrap().is_empty());

    let other: TypedValue =
        serde_json::from_str(r#"{"roles": ["other"]}"#).expect("the unmatched claims");
    sync.sync_role_from_jwt_map(Some(&other), Some(&mut user), Some(&mut equal))
        .await
        .expect("the unmatched role");
    assert_eq!(equal.user_role.as_deref(), Some("internal_user"));
}

#[tokio::test]
async fn proxy_admin_id_promotes_only_the_exact_user() {
    let settings = Settings {
        default_internal_user_params: None,
        max_internal_user_budget: None,
        internal_user_budget_duration: None,
        proxy_admin_id: Some("admin-1".to_owned()),
    };
    let lookup = FakeLookup::default();
    let writes = FakeWrites::default();
    let cache = FakeCache::default();
    let adder = FakeAdder::default();
    let sync = SsoSync {
        settings: &settings,
        jwt: None,
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    let promoted = sync
        .promote_proxy_admin("admin-1", "internal_user".to_owned())
        .await
        .expect("the promotion");
    assert_eq!(promoted, "proxy_admin");
    assert_eq!(
        writes.calls.lock().unwrap().as_slice(),
        &[("admin-1".to_owned(), role_update("proxy_admin"))]
    );
    writes.calls.lock().unwrap().clear();
    let already = sync
        .promote_proxy_admin("admin-1", "proxy_admin".to_owned())
        .await
        .expect("the proxy admin");
    assert_eq!(already, "proxy_admin");
    let other = sync
        .promote_proxy_admin("someone-else", "internal_user".to_owned())
        .await
        .expect("the other user");
    assert_eq!(other, "internal_user");
    assert!(writes.calls.lock().unwrap().is_empty());

    let unset = Settings::default();
    let sync = SsoSync {
        settings: &unset,
        jwt: None,
        lookup: &lookup,
        writes: &writes,
        cache: &cache,
        team_adder: &adder,
    };
    let unchanged = sync
        .promote_proxy_admin("admin-1", "internal_user".to_owned())
        .await
        .expect("the unset identity");
    assert_eq!(unchanged, "internal_user");
    assert!(writes.calls.lock().unwrap().is_empty());
}

#[test]
fn insert_values_preserves_only_valid_sso_roles() {
    let settings = Settings {
        default_internal_user_params: Some(params(vec![
            (
                "user_role",
                JsonData::String("internal_user_viewer".to_owned()),
            ),
            (
                "max_budget",
                JsonData::Number(Number::from_f64(10.0).unwrap()),
            ),
        ])),
        max_internal_user_budget: None,
        internal_user_budget_duration: None,
        proxy_admin_id: None,
    };
    let preserved =
        insert_values(&values(Some("internal_user"), None), &settings).expect("the preserved role");
    assert_eq!(preserved.user_role.as_deref(), Some("internal_user"));
    assert_eq!(preserved.max_budget, Some(decimal("10")));

    let overridden =
        insert_values(&values(Some("agency_admin"), None), &settings).expect("the defaulted role");
    assert_eq!(
        overridden.user_role.as_deref(),
        Some("internal_user_viewer")
    );
}

#[test]
fn insert_values_preserves_explicit_internal_user_budget() {
    let settings = Settings {
        default_internal_user_params: None,
        max_internal_user_budget: Some(Number::from_f64(12.5).unwrap()),
        internal_user_budget_duration: Some("1d".to_owned()),
        proxy_admin_id: None,
    };
    let mut carried = values(Some("internal_user"), Some(decimal("5")));
    carried.budget_duration = Some("7d".to_owned());

    let merged = insert_values(&carried, &settings).expect("the explicit budget");

    assert_eq!(merged.max_budget, Some(decimal("5")));
    assert_eq!(merged.budget_duration.as_deref(), Some("7d"));
}

#[test]
fn insert_values_rejects_non_string_model_entries() {
    let settings = Settings {
        default_internal_user_params: Some(params(vec![(
            "models",
            JsonData::Array(vec![JsonData::Number(Number::from(1_u32))]),
        )])),
        max_internal_user_budget: None,
        internal_user_budget_duration: None,
        proxy_admin_id: None,
    };

    assert!(matches!(
        insert_values(&values(Some("internal_user_viewer"), None), &settings),
        Err(SsoValuesError::NotModels { .. })
    ));
}

#[tokio::test]
async fn postgres_update_writes_email_without_replacing_alias() {
    let harness = postgres_support::Harness::open().await;
    let models = vec!["gpt-4o".to_owned()];
    let teams = vec!["team-a".to_owned()];
    harness
        .seed_user(&postgres_support::Seed {
            user_id: "pg-user",
            email: "old@example.com",
            alias: "Old Alias",
            role: "internal_user",
            models: &models,
            teams: &teams,
        })
        .await;
    let client = harness.client().await;
    let identity = openid(Some(UserRole::InternalUserViewer), &[]);
    let data = build_sso_user_update_data(
        SsoUserIdentity::Custom(&identity),
        Some("New@Example.com"),
        Some("Old Alias"),
    );
    postgres_support::write_update(&client, "pg-user", &data)
        .await
        .expect("the update");
    let stored = harness.user("pg-user").await.expect("the updated row");
    assert_eq!(stored.user_email.as_deref(), Some("new@example.com"));
    assert_eq!(stored.user_alias.as_deref(), Some("Old Alias"));
    assert_eq!(stored.user_role.as_deref(), Some("internal_user_viewer"));
    assert_eq!(stored.models, vec![JsonData::String("gpt-4o".to_owned())]);
    harness.close().await;
}
