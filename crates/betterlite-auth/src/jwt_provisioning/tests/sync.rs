use std::sync::Arc;

use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::records::UserRole as ConfiguredRole;

use crate::jwt_claims::settings::JwtAuthSettings;
use crate::jwt_provisioning::error::ProvisioningError;
use crate::jwt_provisioning::fixtures::rows::{
    claims, jwt_auth_settings, jwt_settings, role_map, user_row,
};
use crate::jwt_provisioning::fixtures::support::{log, recorded};
use crate::jwt_provisioning::fixtures::writes::{RecordingCache, RecordingWrites, proxy_error};
use crate::jwt_provisioning::sync::{SyncContext, sync_user_role_and_teams};

// The setting off means no read, no write and no cache.
#[tokio::test]
async fn sync_disabled_no_writes() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let settings = jwt_settings(None);
    let auth = team_auth();
    let token = claims(r#"{"roles":["admin"],"team_ids":["team-1"]}"#, &auth);
    let mut user = Some(user_row(
        r#"{"user_id":"user-1","teams":["db-team"],"user_role":"internal_user"}"#,
    ));
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert!(recorded(&log).is_empty());
    assert_eq!(user.unwrap().user_role.as_deref(), Some("internal_user"));
}

// No database leaves the row alone even with the setting on.
#[tokio::test]
async fn missing_database_skips_sync() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let settings = role_settings();
    let auth = team_auth();
    let token = claims(r#"{"roles":["admin"],"team_ids":["team-1"]}"#, &auth);
    let mut user = Some(user_row(r#"{"user_id":"user-1","teams":[]}"#));
    let context = SyncContext {
        settings: &settings,
        database_connected: false,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert!(recorded(&log).is_empty());
}

// A user the run never loaded is nothing to sync.
#[tokio::test]
async fn no_user_skips_sync() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let settings = role_settings();
    let auth = team_auth();
    let token = claims(r#"{"roles":["admin"],"team_ids":["team-1"]}"#, &auth);
    let mut user = None;
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert!(recorded(&log).is_empty());
}

// A stored role equal to the mapped one is not written again.
#[tokio::test]
async fn unchanged_role_no_write() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let settings = role_settings();
    let auth = team_auth();
    let token = claims(r#"{"roles":["admin"]}"#, &auth);
    let mut user = Some(user_row(
        r#"{"user_id":"user-1","teams":[],"user_role":"proxy_admin"}"#,
    ));
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert!(recorded(&log).is_empty());
}

// The role write and its cache entry come before the roster patch and its cache entry.
#[tokio::test]
async fn role_before_roster() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let settings = role_settings();
    let auth = team_auth();
    let token = claims(r#"{"roles":["admin"],"team_ids":["new-team"]}"#, &auth);
    let mut user = Some(user_row(
        r#"{"user_id":"user-1","teams":["old-team"],"user_role":"internal_user"}"#,
    ));
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert_eq!(
        recorded(&log),
        [
            "role:user-1:proxy_admin",
            "cache:user-1:60:old-team:proxy_admin",
            "patch:user-1:[\"new-team\"]:[\"old-team\"]",
            "cache:user-1:60:new-team:proxy_admin",
        ]
    );
    let updated = user.unwrap();
    assert_eq!(updated.user_role.as_deref(), Some("proxy_admin"));
    assert_eq!(updated.teams, ["new-team"]);
}

// Without the fallback only the plural claim counts, so a singular claim is dropped and DB teams removed.
#[tokio::test]
async fn plural_claim_removes_team() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let mut settings = jwt_settings(None);
    settings.sync.sync_user_role_and_teams = true;
    let auth = team_auth();
    let token = claims(
        r#"{"team_ids":["new-team","new-team"],"team_id":"singular-team"}"#,
        &auth,
    );
    let mut user = Some(user_row(
        r#"{"user_id":"user-1","teams":["old-team"],"user_role":null}"#,
    ));
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert_eq!(
        recorded(&log),
        [
            "patch:user-1:[\"new-team\"]:[\"old-team\"]",
            "cache:user-1:60:new-team:",
        ]
    );
    assert_eq!(user.unwrap().teams, ["new-team"]);
}

// With the fallback on, a singular claim is added beside the plural one in claim order.
#[tokio::test]
async fn singular_claim_fallback() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let mut settings = jwt_settings(None);
    settings.sync.sync_user_role_and_teams = true;
    settings.routing.fallback_to_db_teams = true;
    let auth = team_auth();
    let token = claims(
        r#"{"team_ids":["plural-team"],"team_id":"singular-team"}"#,
        &auth,
    );
    let mut user = Some(user_row(r#"{"user_id":"user-1","teams":[]}"#));
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert_eq!(
        recorded(&log),
        [
            "patch:user-1:[\"plural-team\", \"singular-team\"]:[]",
            "cache:user-1:60:plural-team|singular-team:",
        ]
    );
    assert_eq!(user.unwrap().teams, ["plural-team", "singular-team"]);
}

// The fallback with no claim at all preserves the DB teams and writes nothing.
#[tokio::test]
async fn no_claim_preserves_db() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let mut settings = jwt_settings(None);
    settings.sync.sync_user_role_and_teams = true;
    settings.routing.fallback_to_db_teams = true;
    let auth = team_auth();
    let token = claims(r#"{"sub":"user-1"}"#, &auth);
    let mut user = Some(user_row(r#"{"user_id":"user-1","teams":["db-team"]}"#));
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert!(recorded(&log).is_empty());
    assert_eq!(user.unwrap().teams, ["db-team"]);
}

// Without the fallback, a token with no team claim at all removes every stored team.
#[tokio::test]
async fn no_fallback_removes_db() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let mut settings = jwt_settings(None);
    settings.sync.sync_user_role_and_teams = true;
    let auth = team_auth();
    let token = claims(r#"{"sub":"user-1"}"#, &auth);
    let mut user = Some(user_row(r#"{"user_id":"user-1","teams":["db-team"]}"#));
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert_eq!(
        recorded(&log),
        ["patch:user-1:[]:[\"db-team\"]", "cache:user-1:60::"]
    );
    assert!(user.unwrap().teams.is_empty());
}

// The cache write takes the TTL its owner reports.
#[tokio::test]
async fn cache_ttl_from_owner() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log));
    let cache = RecordingCache::new(Arc::clone(&log), 42.5_f64);
    let mut settings = jwt_settings(None);
    settings.sync.sync_user_role_and_teams = true;
    let auth = team_auth();
    let token = claims(r#"{"team_ids":["new-team"]}"#, &auth);
    let mut user = Some(user_row(r#"{"user_id":"user-1","teams":[]}"#));
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap();
    assert_eq!(
        recorded(&log),
        [
            "patch:user-1:[\"new-team\"]:[]",
            "cache:user-1:42.5:new-team:"
        ]
    );
}

// A role write the database refuses stops before the roster patch.
#[tokio::test]
async fn role_write_failure_propagates() {
    let log = log();
    let writes = RecordingWrites::new(Arc::clone(&log))
        .failing_role(proxy_error("internal_server_error", 500));
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let settings = role_settings();
    let auth = team_auth();
    let token = claims(r#"{"roles":["admin"],"team_ids":["new-team"]}"#, &auth);
    let mut user = Some(user_row(
        r#"{"user_id":"user-1","teams":[],"user_role":null}"#,
    ));
    let context = SyncContext {
        settings: &settings,
        database_connected: true,
        writes: &writes,
        cache: &cache,
    };
    let error = sync_user_role_and_teams(&token, &context, &mut user)
        .await
        .unwrap_err();
    let ProvisioningError::Proxy(exception) = error else {
        panic!("the write service's own exception is re-raised");
    };
    assert_eq!(exception.code, "500");
    assert_eq!(recorded(&log), ["role:user-1:proxy_admin"]);
    assert_eq!(user.unwrap().user_role, None);
}

fn role_settings() -> Settings {
    let mut settings = jwt_settings(Some(vec![role_map("admin", ConfiguredRole::ProxyAdmin)]));
    settings.sync.sync_user_role_and_teams = true;
    settings.rbac.roles_jwt_field = Some(String::from("roles"));
    settings
}

// The claim readers' own settings: the claim-path team fields are B760's, not the config section's.
fn team_auth() -> JwtAuthSettings {
    jwt_auth_settings(r#"{"team_ids_jwt_field":"team_ids","team_id_jwt_field":"team_id"}"#)
}
