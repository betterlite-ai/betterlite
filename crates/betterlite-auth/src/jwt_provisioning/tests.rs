#![cfg(test)]

mod objects;
mod postgres;
mod provision;
mod sync;
mod team_mapping;
mod user_info;

use std::sync::Arc;

use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::records::UserRole as ConfiguredRole;

use crate::jwt_claims::settings::JwtAuthSettings;

use self::postgres::{Pg, PgWrites, pinned_schema, pinned_seed};
use super::fixtures::rows::{claims, jwt_auth_settings, jwt_settings, role_map, user_row};
use super::fixtures::support::{log, recorded};
use super::fixtures::writes::RecordingCache;
use super::sync::{SyncContext, sync_user_role_and_teams};

// The two-stage provisioning run over rows a second initialization wrote: role first, then the roster.
#[tokio::test]
async fn postgres_pinned_rows() {
    let database = Pg::start(vec![pinned_schema(), pinned_seed()]).await;
    let log = log();
    let writes = PgWrites::new(database.pool.clone());
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let settings = sync_settings();
    let auth_settings = team_auth();
    let token = claims(
        r#"{"roles":["admin"],"team_ids":["new-team"]}"#,
        &auth_settings,
    );
    let mut user = Some(user_row(r#"{"user_id":"user-1","teams":["old-team"]}"#));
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
        database.user_role("user-2").await,
        Some("internal_user".to_owned())
    );
    assert_eq!(
        database.user_role("user-1").await,
        Some("proxy_admin".to_owned())
    );
    assert_eq!(
        database.teams_of("user-1").await,
        vec![String::from("new-team")]
    );
    assert_eq!(
        database.teams_of("user-2").await,
        vec![String::from("old-team")]
    );
    assert!(recorded(&log).iter().any(|line| line.contains("new-team")));
    database.close().await;
}

// A roster write the database refuses leaves the role row and the cached claim set in place.
#[tokio::test]
async fn postgres_failure_effects() {
    let database = Pg::start(vec![pinned_schema(), pinned_seed()]).await;
    let log = log();
    let writes = PgWrites::new(database.pool.clone());
    let cache = RecordingCache::new(Arc::clone(&log), 60.0_f64);
    let settings = sync_settings();
    let auth_settings = team_auth();
    let token = claims(
        r#"{"roles":["admin"],"team_ids":["new-team","broken-team"]}"#,
        &auth_settings,
    );
    let mut user = Some(user_row(r#"{"user_id":"user-1","teams":["old-team"]}"#));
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
        database.user_role("user-1").await,
        Some("proxy_admin".to_owned())
    );
    assert_eq!(
        database.teams_of("user-1").await,
        vec![String::from("new-team")]
    );
    assert!(
        recorded(&writes.log)
            .iter()
            .any(|line| line.starts_with("roster failed user-1 broken-team"))
    );
    assert!(
        recorded(&log)
            .iter()
            .any(|line| line == "cache:user-1:60:new-team|broken-team:proxy_admin")
    );
    database.close().await;
}

fn sync_settings() -> Settings {
    let mut settings = jwt_settings(Some(vec![role_map("admin", ConfiguredRole::ProxyAdmin)]));
    settings.sync.sync_user_role_and_teams = true;
    settings.rbac.roles_jwt_field = Some(String::from("roles"));
    settings
}

// The claim readers' own settings: the claim-path team fields are B760's, not the config section's.
fn team_auth() -> JwtAuthSettings {
    jwt_auth_settings(r#"{"team_ids_jwt_field":"team_ids","team_id_jwt_field":"team_id"}"#)
}
