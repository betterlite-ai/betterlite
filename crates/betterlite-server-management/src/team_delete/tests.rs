#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_auth::auth_cache::gateway_cache;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, SpendCounterCache, UsageInvalidationCache,
};
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::auth_cache::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, Utc};
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_postgres::NoTls;

use crate::access_group_sync::team::TEAM_ADVISORY_LOCK_SQL;
use crate::member_request_contracts::team::DeleteTeamRequest;
use crate::model_reconcile_lock::ModelReconcileLock;
use crate::model_team_assignment::types::ModelEviction;
use crate::team_delete::archive::{DeletedTeam, deleted_records};
use crate::team_delete::error::TeamDeleteError;
use crate::team_delete::fixtures::decode::team_from_json;
use crate::team_delete::fixtures::run::{FixedClock, Outcome, run, run_with_tables};
use crate::team_delete::fixtures::world::{CallerSpec, Spec, Stage};
use crate::team_delete::models::PostgresModelDeletion;
use crate::team_delete::ports::TeamDeleteTables as _;
use crate::team_delete::ports::TeamModelDeletion as _;
use crate::team_delete::postgres::PostgresTeamDelete;
use crate::team_member_delete::postgres::MEMBER_TX_TIMEOUT;

const CALLEE: &str = "sk-admin-key";

fn object(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

fn row(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn spec(team_ids: &[&str]) -> Spec {
    Spec {
        team_ids: team_ids.iter().map(|id| (*id).to_owned()).collect(),
        teams: Vec::new(),
        audit_teams: Vec::new(),
        keys: Vec::new(),
        jwt_cache_keys: Vec::new(),
        users: Vec::new(),
        memberships: Vec::new(),
        audit_enabled: false,
        fail_at: None,
        caller: CallerSpec {
            user_id: Some(String::from("admin-user")),
            user_role: Some(String::from("proxy_admin")),
            api_key: Some(String::from(CALLEE)),
            team_id: None,
            metadata: None,
            team_metadata: None,
            org_admin: false,
        },
        litellm_changed_by: None,
    }
}

fn team(id: &str, alias: &str, roster: &str) -> JsonData {
    object(&format!(
        r#"{{"team_id":"{id}","team_alias":"{alias}","admins":[],"members":[],"members_with_roles":{roster},"metadata":{{}},"model_spend":{{}},"model_max_budget":{{}},"models":[],"created_at":"2026-01-01T00:00:00","updated_at":"2026-01-01T00:00:00"}}"#
    ))
}

fn key(token: &str, team_id: &str, user_id: &str) -> JsonData {
    object(&format!(
        r#"{{"token":"{token}","key_name":"name-{token}","user_id":"{user_id}","team_id":"{team_id}","models":[],"allowed_cache_controls":[],"created_at":"2026-01-01T00:00:00","updated_at":"2026-01-01T00:00:00"}}"#
    ))
}

fn user(user_id: &str, email: &str, teams: &[&str]) -> JsonData {
    let joined = teams
        .iter()
        .map(|team_id| format!(r#""{team_id}""#))
        .collect::<Vec<String>>()
        .join(",");
    object(&format!(
        r#"{{"user_id":"{user_id}","user_email":"{email}","teams":[{joined}]}}"#
    ))
}

fn membership(user_id: &str, team_id: &str) -> JsonData {
    object(&format!(
        r#"{{"user_id":"{user_id}","team_id":"{team_id}"}}"#
    ))
}

const fn errors(outcome: &Outcome) -> (&str, u16) {
    (outcome.error.as_str(), outcome.status)
}

#[tokio::test]
async fn delete_empty_and_null() {
    let empty = DeleteTeamRequest::from_value(&serde_json::from_str(r#"{"team_ids":[]}"#).unwrap())
        .unwrap();
    assert!(empty.team_ids.is_empty());
    let null =
        DeleteTeamRequest::from_value(&serde_json::from_str(r#"{"team_ids":null}"#).unwrap());
    let rejected = null.unwrap_err();
    assert!(rejected.to_string().contains("expected a sequence"));
    let repeated = DeleteTeamRequest::from_value(
        &serde_json::from_str(r#"{"team_ids":["b","a","b"]}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(repeated.team_ids, vec!["b", "a"]);
    let outcome = run(&spec(&[])).await.unwrap();
    assert_eq!(outcome.status, 200);
    assert!(outcome.deleted_teams.is_empty());
    assert_eq!(
        outcome.events,
        vec![
            "keys:",
            "key_delete:",
            "models:",
            "membership_delete:",
            "final_delete:",
            "final_membership_delete:",
        ]
    );
}

fn all_targets_input() -> Spec {
    let mut input = spec(&["team-two", "team-one"]);
    input.teams = vec![
        team(
            "team-one",
            "alias-one",
            r#"[{"user_id":"u1","user_email":null,"role":"user"}]"#,
        ),
        team(
            "team-two",
            "alias-two",
            r#"[{"user_id":"u2","user_email":null,"role":"user"}]"#,
        ),
    ];
    input.keys = vec![
        key("key-two", "team-two", "u2"),
        key("key-one", "team-one", "u1"),
    ];
    input.jwt_cache_keys = vec![String::from("jwt-one"), String::from("jwt-two")];
    input.users = vec![
        user("u1", "one@example.com", &["team-one"]),
        user("u2", "two@example.com", &["team-two"]),
    ];
    input.memberships = vec![membership("u1", "team-one"), membership("u2", "team-two")];
    input
}

const ALL_TARGETS_EVENTS: &[&str] = &[
    "read:team-two",
    "read:team-one",
    "archive:team-two,team-one",
    "keys:team-two,team-one",
    "key_archive:key-two,key-one",
    "key_delete:team-two,team-one",
    "key_cache:key-two,key-one",
    "jwt_evict:jwt-one,jwt-two",
    "models:team-two,team-one",
    "user_sweep:team-two",
    "user_sweep:team-one",
    "membership_delete:team-two,team-one",
    "final_lock:team-one",
    "final_lock:team-two",
    "final_delete:team-two,team-one",
    "final_user_sweep:team-two",
    "final_user_sweep:team-one",
    "final_membership_delete:team-two,team-one",
    "team_cache:team-two:alias-two",
    "team_cache:team-one:alias-one",
    "member_evict:u2",
    "member_spend:team-two:u2",
    "member_evict:u1",
    "member_spend:team-one:u1",
    "sync:team-two",
    "sync:team-one",
];

#[tokio::test]
async fn all_targets_before_archive() {
    let outcome = run(&all_targets_input()).await.unwrap();
    assert_eq!(outcome.deleted_teams, vec!["team-two", "team-one"]);
    assert_eq!(outcome.archives.len(), 2);
    assert_eq!(outcome.events, ALL_TARGETS_EVENTS);
    assert!(outcome.teams.is_empty());
    assert!(outcome.memberships.is_empty());
}

#[tokio::test]
async fn read_error_is_404() {
    let mut missing = spec(&["absent"]);
    missing.teams = vec![team("team-one", "alias-one", "[]")];
    let outcome = run(&missing).await.unwrap();
    assert_eq!(
        errors(&outcome),
        ("Team not found, passed team_id=absent", 404)
    );
    assert_eq!(outcome.events, vec!["read:absent"]);

    let mut failing = spec(&["team-one"]);
    failing.teams = vec![team("team-one", "alias-one", "[]")];
    failing.fail_at = Some(Stage::Read);
    let failed = run(&failing).await.unwrap();
    assert_eq!(
        errors(&failed),
        ("Team not found, passed team_id=team-one", 404)
    );
    assert_eq!(failed.events, vec!["read:team-one"]);
    assert!(failed.archives.is_empty());
}

#[tokio::test]
async fn stage_failure_stops_before_archive() {
    let mut failing = spec(&["team-one"]);
    failing.teams = vec![team("team-one", "alias-one", "[]")];
    failing.fail_at = Some(Stage::Archive);
    let outcome = run(&failing).await.unwrap();
    assert_eq!(errors(&outcome), ("Internal Server Error", 500));
    assert!(outcome.archives.is_empty());
    assert!(outcome.deleted.is_empty());
}

fn scope_caller(user_id: &str, user_role: Option<&str>, org_admin: bool) -> CallerSpec {
    CallerSpec {
        user_id: Some(user_id.to_owned()),
        user_role: user_role.map(String::from),
        api_key: Some(String::from(CALLEE)),
        team_id: None,
        metadata: None,
        team_metadata: None,
        org_admin,
    }
}

fn delete_scope_input(caller: CallerSpec) -> Spec {
    Spec {
        teams: vec![object(
            r#"{"team_id":"team-one","team_alias":"alias-one","organization_id":"org-one","members_with_roles":[{"user_id":"team-admin","user_email":null,"role":"admin"}],"metadata":{},"model_spend":{},"model_max_budget":{},"created_at":"2026-01-01T00:00:00","updated_at":"2026-01-01T00:00:00"}"#,
        )],
        caller,
        ..spec(&["team-one"])
    }
}

#[tokio::test]
async fn delete_scope_matrix() {
    let admin = run(&delete_scope_input(scope_caller("team-admin", None, false)))
        .await
        .unwrap();
    assert_eq!(admin.status, 200);
    let proxy = run(&delete_scope_input(scope_caller(
        "proxy-admin",
        Some("proxy_admin"),
        false,
    )))
    .await
    .unwrap();
    assert_eq!(proxy.status, 200);
    let organization = run(&delete_scope_input(scope_caller("org-admin", None, true)))
        .await
        .unwrap();
    assert_eq!(organization.status, 200);
    let outsider = run(&delete_scope_input(scope_caller("outsider", None, false)))
        .await
        .unwrap();
    assert_eq!(
        errors(&outsider),
        ("You do not have access to this team", 403)
    );
    assert_eq!(outsider.events, vec!["read:team-one"]);
    assert!(outsider.archives.is_empty());
}

fn archive_records() -> Vec<JsonValue> {
    let other = team_from_json(&team("team-two", "alias-two", "[]")).unwrap();
    let team = team_from_json(&object(
        r#"{"team_id":"team-one","team_alias":"alias-one","organization_id":"org-one","members_with_roles":[{"user_id":"u1","user_email":"one@example.com","role":"admin"}],"metadata":{"cipher":"sealed-text"},"model_spend":{"m1":10.5},"model_max_budget":{"m1":20.5},"router_settings":{"num_retries":2},"budget_limits":[{"budget_duration":"1d","max_budget":1.5}],"default_team_member_models":["m1"],"model_id":7,"created_at":"2026-01-01T00:00:00","updated_at":"2026-01-02T00:00:00"}"#,
    ))
    .unwrap();
    let deleted_at = DateTime::<Utc>::UNIX_EPOCH;
    deleted_records(&[
        DeletedTeam {
            team: &team,
            deleted_at,
            deleted_by: Some("admin-user"),
            deleted_by_api_key: Some(CALLEE),
            litellm_changed_by: Some("header-actor"),
        },
        DeletedTeam {
            team: &other,
            deleted_at,
            deleted_by: Some("admin-user"),
            deleted_by_api_key: Some(CALLEE),
            litellm_changed_by: None,
        },
    ])
    .unwrap()
}

fn assert_archive_identity(records: &[JsonValue]) {
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["deleted_at"], records[1]["deleted_at"]);
    assert_eq!(records[0]["deleted_by"], "admin-user");
    assert_eq!(records[0]["deleted_by_api_key"], CALLEE);
    assert_eq!(records[0]["litellm_changed_by"], "header-actor");
    assert!(records[1]["litellm_changed_by"].is_null());
}

fn assert_archive_payload(records: &[JsonValue]) {
    let roster: JsonValue =
        serde_json::from_str(records[0]["members_with_roles"].as_str().unwrap()).unwrap();
    assert_eq!(roster[0]["user_id"], "u1");
    let metadata: JsonValue =
        serde_json::from_str(records[0]["metadata"].as_str().unwrap()).unwrap();
    assert_eq!(metadata["cipher"], "sealed-text");
    let spend: JsonValue =
        serde_json::from_str(records[0]["model_spend"].as_str().unwrap()).unwrap();
    assert_eq!(spend["m1"].as_f64(), Some(10.5_f64));
    let settings: JsonValue =
        serde_json::from_str(records[0]["router_settings"].as_str().unwrap()).unwrap();
    assert_eq!(settings["num_retries"], 2_i32);
    assert!(records[0].get("litellm_model_table").is_none());
    assert!(records[0].get("object_permission").is_none());
    assert!(records[0].get("id").is_none());
    assert!(records[0].get("budget_limits").is_none());
    assert!(records[0].get("default_team_member_models").is_none());
}

#[test]
fn archive_json() {
    let records = archive_records();
    assert_archive_identity(&records);
    assert_archive_payload(&records);
}

#[tokio::test]
async fn audit_archive_identity_difference() {
    let mut input = spec(&["team-one"]);
    input.audit_enabled = true;
    input.litellm_changed_by = Some(String::from("header-actor"));
    input.teams = vec![team(
        "team-one",
        "alias-one",
        r#"[{"user_id":"u1","user_email":null,"role":"admin"}]"#,
    )];
    input.audit_teams = vec![object(
        r#"{"team_id":"team-one","team_alias":"alias-one","members_with_roles":[{"user_id":"u1","user_email":null,"role":"admin"}],"metadata":{"audit_view":true},"model_spend":{},"model_max_budget":{},"created_at":"2026-01-01T00:00:00","updated_at":"2026-01-01T00:00:00"}"#,
    )];
    input.caller.metadata = Some(object(r#"{"allow_litellm_changed_by_header":true}"#));
    let allowed = run(&input).await.unwrap();
    assert_eq!(allowed.status, 200);
    assert_eq!(allowed.audits.len(), 1);
    let audit = &allowed.audits[0];
    assert_eq!(audit["object_id"], "team-one");
    assert_eq!(audit["changed_by"], "header-actor");
    // UserAPIKeyAuth hashes an sk- caller key, and the audit stores that hash
    assert_eq!(
        audit["changed_by_api_key"],
        "1d71265f679cf044facdd9cbfdc3483b1d401dc974733d739df8aab86934fd4c"
    );
    assert_eq!(audit["updated_values"], "{}");
    assert_eq!(audit["before_value"]["metadata"]["audit_view"], true);
    assert!(audit["before_value"]["team_alias"].is_string());
    assert_eq!(allowed.archives[0]["metadata"], row("{}"));

    input.caller.metadata = None;
    let denied = run(&input).await.unwrap();
    assert_eq!(denied.audits[0]["changed_by"], "admin-user");
    assert_eq!(denied.archives[0]["litellm_changed_by"], "header-actor");
    assert_eq!(denied.archives[0]["deleted_by"], "admin-user");
}

#[tokio::test]
async fn key_archive_delete_cache_order() {
    let mut input = spec(&["team-one"]);
    input.teams = vec![team("team-one", "alias-one", "[]")];
    input.keys = vec![key("key-one", "team-one", "u1")];
    input.jwt_cache_keys = vec![String::from("jwt-one")];
    input.audit_enabled = true;
    let outcome = run(&input).await.unwrap();
    assert_eq!(outcome.status, 200);
    assert_eq!(outcome.key_archives, vec!["key-one"]);
    assert_eq!(outcome.key_audits, vec!["key-one"]);
    let events = &outcome.events;
    let position = |wanted: &str| {
        events
            .iter()
            .position(|event| event == wanted)
            .unwrap_or_else(|| panic!("{wanted} is missing"))
    };
    assert!(position("keys:team-one") < position("key_archive:key-one"));
    assert!(position("key_archive:key-one") < position("key_delete:team-one"));
    assert!(position("key_delete:team-one") < position("key_cache:key-one"));
    assert!(position("key_cache:key-one") < position("jwt_evict:jwt-one"));
    assert!(position("jwt_evict:jwt-one") < position("models:team-one"));
}

#[tokio::test]
async fn model_failure_leaves_prior_effects() {
    let mut input = spec(&["team-one"]);
    input.teams = vec![team(
        "team-one",
        "alias-one",
        r#"[{"user_id":"u1","user_email":null,"role":"user"}]"#,
    )];
    input.keys = vec![key("key-one", "team-one", "u1")];
    input.users = vec![user("u1", "one@example.com", &["team-one", "team-keep"])];
    input.memberships = vec![membership("u1", "team-one")];
    input.fail_at = Some(Stage::Models);
    let outcome = run(&input).await.unwrap();
    assert_eq!(outcome.status, 500);
    assert_eq!(outcome.archives.len(), 1);
    assert_eq!(outcome.key_archives, vec!["key-one"]);
    assert_eq!(outcome.teams, vec!["team-one"]);
    assert!(outcome.deleted.is_empty());
    assert_eq!(outcome.users[0].teams, vec!["team-one", "team-keep"]);
    assert_eq!(outcome.memberships.len(), 1);
    assert_eq!(
        outcome.events.last().map(String::as_str),
        Some("models:team-one")
    );
}

#[tokio::test]
async fn stale_user_reference_sweep() {
    let mut input = spec(&["team-one"]);
    input.teams = vec![team(
        "team-one",
        "alias-one",
        r#"[{"user_id":"roster-user","user_email":null,"role":"user"}]"#,
    )];
    input.users = vec![
        user(
            "stale-user",
            "stale@example.com",
            &["team-one", "team-keep"],
        ),
        user("roster-user", "roster@example.com", &["team-one"]),
    ];
    input.memberships = vec![
        membership("stale-user", "team-one"),
        membership("stale-user", "team-keep"),
    ];
    let outcome = run(&input).await.unwrap();
    assert_eq!(outcome.status, 200);
    assert_eq!(outcome.users[0].teams, vec!["team-keep"]);
    assert!(outcome.users[1].teams.is_empty());
    assert_eq!(outcome.memberships.len(), 1);
    assert_eq!(outcome.memberships[0].team_id, "team-keep");
}

#[tokio::test]
async fn email_only_identity_recovery() {
    let mut input = spec(&["team-one"]);
    input.teams = vec![team(
        "team-one",
        "alias-one",
        r#"[{"user_id":"u1","user_email":null,"role":"user"},{"user_id":null,"user_email":"B@x","role":"user"},{"user_id":null,"user_email":"a@x","role":"user"}]"#,
    )];
    input.users = vec![
        user("user-b", "b@x", &["team-one"]),
        user("user-a", "A@X", &["team-one"]),
    ];
    let outcome = run(&input).await.unwrap();
    assert_eq!(outcome.status, 200);
    assert!(
        outcome
            .events
            .contains(&String::from("email_lookup:B@x,a@x"))
    );
    assert!(
        outcome
            .events
            .contains(&String::from("member_evict:u1,user-a,user-b"))
    );
    assert!(
        outcome
            .events
            .contains(&String::from("member_spend:team-one:user-a"))
    );
    assert!(
        outcome
            .events
            .contains(&String::from("member_spend:team-one:user-b"))
    );
}

#[tokio::test]
async fn post_commit_cache_failure() {
    let mut input = spec(&["team-one"]);
    input.teams = vec![team(
        "team-one",
        "alias-one",
        r#"[{"user_id":"u1","user_email":null,"role":"user"}]"#,
    )];
    input.users = vec![user("u1", "one@example.com", &["team-one"])];
    input.fail_at = Some(Stage::MemberSpend);
    let outcome = run(&input).await.unwrap();
    assert_eq!(outcome.status, 500);
    assert_eq!(outcome.deleted, vec!["team-one"]);
    assert!(outcome.teams.is_empty());
    assert!(outcome.users[0].teams.is_empty());
    assert!(
        outcome
            .events
            .contains(&String::from("team_cache:team-one:alias-one"))
    );
    assert!(
        outcome
            .events
            .contains(&String::from("member_spend:team-one:u1"))
    );
    assert!(!outcome.events.contains(&String::from("sync:team-one")));
}

#[tokio::test]
async fn empty_roster_metric_then_sync() {
    let mut input = spec(&["team-two", "team-one"]);
    input.teams = vec![
        team(
            "team-one",
            "alias-one",
            r#"[{"user_id":"u1","user_email":null,"role":"user"}]"#,
        ),
        team("team-two", "alias-two", "[]"),
    ];
    let outcome = run(&input).await.unwrap();
    assert_eq!(outcome.status, 200);
    assert_eq!(
        outcome.metrics,
        vec![
            "metric:team=team-two,team_alias=alias-two:0",
            "metric:team=team-one,team_alias=alias-one:0",
        ]
    );
    let events = &outcome.events;
    let sync = events
        .iter()
        .position(|event| event == "sync:team-two")
        .unwrap();
    assert_eq!(events[sync + 1], "sync:team-one");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("sync:"))
            .count(),
        2_usize
    );
}

// ---- Postgres-backed tests -------------------------------------------------

const TEAM_COUNT: &str = r#"SELECT count(*) FROM "LiteLLM_TeamTable" WHERE team_id = 'team-a'"#;
const DELETED_TEAM_COUNT: &str =
    r#"SELECT count(*) FROM "LiteLLM_DeletedTeamTable" WHERE team_id = 'team-a'"#;
const TOKEN_COUNT: &str =
    r#"SELECT count(*) FROM "LiteLLM_VerificationToken" WHERE team_id = 'team-a'"#;
const ARCHIVED_KEY_COUNT: &str =
    r#"SELECT count(*) FROM "LiteLLM_DeletedVerificationToken" WHERE token = 'hashed-key-a'"#;
const MEMBERSHIP_COUNT: &str =
    r#"SELECT count(*) FROM "LiteLLM_TeamMembership" WHERE team_id = 'team-a'"#;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Db {
    fixture: PostgresFixture,
    store: PostgresStore,
}

impl Db {
    async fn execute(&self, sql: &str) {
        self.store
            .pool
            .as_ref()
            .unwrap()
            .get()
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    async fn scalar_i64(&self, sql: &str) -> i64 {
        let client = self.store.pool.as_ref().unwrap().get().await.unwrap();
        client.query_one(sql, &[]).await.unwrap().get(0)
    }

    async fn scalar_text(&self, sql: &str) -> String {
        let client = self.store.pool.as_ref().unwrap().get().await.unwrap();
        client.query_one(sql, &[]).await.unwrap().get(0)
    }

    async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        self.fixture.close_async().await.unwrap();
    }
}

async fn database(seed: &str) -> Db {
    let url = Environment::parse_from(["team-delete-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(4).build().unwrap();
    if !seed.is_empty() {
        pool.get().await.unwrap().batch_execute(seed).await.unwrap();
    }
    Db {
        fixture,
        store: PostgresStore { pool: Some(pool) },
    }
}

fn pg_seed() -> String {
    String::from(
        r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, admins, members, members_with_roles, metadata, model_spend, model_max_budget, router_settings, created_at, updated_at) VALUES ('team-a', 'Alias A', ARRAY[]::text[], ARRAY['u1']::text[], '[{"user_id":"u1","user_email":null,"role":"user"},{"user_id":null,"user_email":"email-user@example","role":"user"}]'::jsonb, '{"cipher":"sealed-text"}'::jsonb, '{"m1":10.5}'::jsonb, '{"m1":20.5}'::jsonb, '{"num_retries":2}'::jsonb, '2026-01-01 00:00:00', '2026-01-01 00:00:00');
INSERT INTO "LiteLLM_UserTable" (user_id, user_email, teams) VALUES ('u1', 'one@example.com', ARRAY['team-a','team-keep']::text[]), ('email-user', 'email-user@example', ARRAY['team-a','team-keep-2']::text[]);
INSERT INTO "LiteLLM_VerificationToken" (token, key_name, user_id, team_id, created_at, updated_at) VALUES ('hashed-key-a', 'key-a', 'u1', 'team-a', '2026-01-01 00:00:00', '2026-01-01 00:00:00'), ('hashed-key-b', 'key-b', 'u1', 'team-b', '2026-01-01 00:00:00', '2026-01-01 00:00:00');
INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id) VALUES ('u1', 'team-a'), ('u1', 'team-b');
"#,
    )
}

fn pg_spec() -> Spec {
    spec(&["team-a"])
}

fn invalidation() -> AuthInvalidation {
    let settings = Settings::default();
    let dual = DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 0.0_f64);
    let ordinary = LocalMemoryOps::new(1024, Arc::clone(&clock)).unwrap();
    let key_objects = LocalMemoryOps::new(1024, Arc::clone(&clock)).unwrap();
    let cache = gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        dual,
        settings.management_object_ttl,
    );
    let auth: Arc<dyn AuthInvalidationCache> = Arc::new(cache);
    let counter_memory = LocalMemoryOps::new(1024, clock).unwrap();
    let counters = Arc::new(DualCache::new(Arc::new(counter_memory), None, dual));
    let cloned_counters = Arc::clone(&counters);
    let usage: Arc<dyn UsageInvalidationCache> = cloned_counters;
    let spend: Arc<dyn SpendCounterCache> = counters;
    AuthInvalidation {
        auth,
        usage: Some(usage),
        spend,
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: settings.management_object_ttl,
    }
}

async fn run_pg(db: &Db, spec: &Spec) -> Outcome {
    let invalidation = invalidation();
    let clock = FixedClock;
    let tables = PostgresTeamDelete {
        store: &db.store,
        cache: &invalidation,
        clock: &clock,
        timeout: MEMBER_TX_TIMEOUT,
    };
    run_with_tables(spec, &tables).await.unwrap()
}

fn trigger(stage: &str, table: &str) -> String {
    format!(
        "CREATE OR REPLACE FUNCTION team_delete_fail() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected failure'; END $$;CREATE TRIGGER team_delete_fail_{stage} BEFORE DELETE OR INSERT ON \"{table}\" FOR EACH ROW EXECUTE FUNCTION team_delete_fail();"
    )
}

async fn assert_pinned_team_rows(db: &Db) {
    assert_eq!(db.scalar_i64(TEAM_COUNT).await, 0);
    let archived = db
        .scalar_text(
            r#"SELECT concat_ws('|', team_alias, deleted_by, deleted_by_api_key, COALESCE(litellm_changed_by, '<null>'), deleted_at::text) FROM "LiteLLM_DeletedTeamTable" WHERE team_id = 'team-a'"#,
        )
        .await;
    // LiteLLM's UserAPIKeyAuth validator hashes an sk- caller key before the tombstone stores it
    assert_eq!(
        archived,
        "Alias A|admin-user|1d71265f679cf044facdd9cbfdc3483b1d401dc974733d739df8aab86934fd4c|<null>|1970-01-01 00:00:00"
    );
    // LiteLLM json.dumps the JSON fields and Prisma stores that text as a jsonb string, so read each one back first
    let payload = db
        .scalar_text(
            r#"SELECT concat_ws('|', ((members_with_roles #>> '{}')::jsonb) -> 0 ->> 'user_id', jsonb_array_length((members_with_roles #>> '{}')::jsonb)::text, ((metadata #>> '{}')::jsonb) ->> 'cipher', ((model_spend #>> '{}')::jsonb) ->> 'm1', ((router_settings #>> '{}')::jsonb) ->> 'num_retries') FROM "LiteLLM_DeletedTeamTable" WHERE team_id = 'team-a'"#,
        )
        .await;
    assert_eq!(payload, "u1|2|sealed-text|10.5|2");
    let id = db
        .scalar_text(r#"SELECT id FROM "LiteLLM_DeletedTeamTable" WHERE team_id = 'team-a'"#)
        .await;
    assert!(!id.is_empty());
}

async fn assert_pinned_key_rows(db: &Db) {
    assert_eq!(db.scalar_i64(TOKEN_COUNT).await, 0);
    assert_eq!(
        db.scalar_i64(
            r#"SELECT count(*) FROM "LiteLLM_VerificationToken" WHERE team_id = 'team-b'"#
        )
        .await,
        1
    );
    assert_eq!(db.scalar_i64(ARCHIVED_KEY_COUNT).await, 1);
    assert_eq!(
        db.scalar_text(
            r#"SELECT concat_ws('|', user_id, deleted_by) FROM "LiteLLM_DeletedVerificationToken" WHERE token = 'hashed-key-a'"#
        )
        .await,
        "u1|admin-user"
    );
}

async fn assert_pinned_member_rows(db: &Db) {
    let teams_u1 = db
        .scalar_text(r#"SELECT teams::text FROM "LiteLLM_UserTable" WHERE user_id = 'u1'"#)
        .await;
    let teams_email = db
        .scalar_text(r#"SELECT teams::text FROM "LiteLLM_UserTable" WHERE user_id = 'email-user'"#)
        .await;
    let deleted_members = db.scalar_i64(MEMBERSHIP_COUNT).await;
    let other_members = db
        .scalar_i64(r#"SELECT count(*) FROM "LiteLLM_TeamMembership" WHERE team_id = 'team-b'"#)
        .await;
    assert_eq!(
        (
            teams_u1.as_str(),
            teams_email.as_str(),
            deleted_members,
            other_members
        ),
        ("{team-keep}", "{team-keep-2}", 0, 1)
    );
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let db = database(&pg_seed()).await;
    let outcome = run_pg(&db, &pg_spec()).await;
    assert_eq!(outcome.status, 200);
    assert_eq!(outcome.deleted_teams, vec!["team-a"]);
    assert_pinned_team_rows(&db).await;
    assert_pinned_key_rows(&db).await;
    assert_pinned_member_rows(&db).await;
    db.close().await;
}

struct FailureCase {
    stage: &'static str,
    table: &'static str,
    team_rows: i64,
    archived_teams: i64,
    archived_keys: i64,
    token_rows: i64,
    membership_rows: i64,
    user_teams: &'static str,
}

async fn assert_failure_effects(case: &FailureCase) {
    let db = database(&pg_seed()).await;
    db.execute(&trigger(case.stage, case.table)).await;
    let outcome = run_pg(&db, &pg_spec()).await;
    assert_eq!(outcome.status, 500);
    assert_failure_rows(&db, case).await;
    db.close().await;
}

async fn assert_failure_rows(db: &Db, case: &FailureCase) {
    assert_eq!(db.scalar_i64(TEAM_COUNT).await, case.team_rows);
    assert_eq!(db.scalar_i64(DELETED_TEAM_COUNT).await, case.archived_teams);
    assert_eq!(db.scalar_i64(ARCHIVED_KEY_COUNT).await, case.archived_keys);
    assert_eq!(db.scalar_i64(TOKEN_COUNT).await, case.token_rows);
    assert_eq!(db.scalar_i64(MEMBERSHIP_COUNT).await, case.membership_rows);
    let teams = r#"SELECT teams::text FROM "LiteLLM_UserTable" WHERE user_id = 'u1'"#;
    assert_eq!(db.scalar_text(teams).await, case.user_teams);
}

const ARCHIVE_FAILURE: FailureCase = FailureCase {
    stage: "archive",
    table: "LiteLLM_DeletedTeamTable",
    team_rows: 1,
    archived_teams: 0,
    archived_keys: 0,
    token_rows: 1,
    membership_rows: 1,
    user_teams: "{team-a,team-keep}",
};

const KEY_FAILURE: FailureCase = FailureCase {
    stage: "key_delete",
    table: "LiteLLM_VerificationToken",
    team_rows: 1,
    archived_teams: 1,
    archived_keys: 1,
    token_rows: 1,
    membership_rows: 1,
    user_teams: "{team-a,team-keep}",
};

const MEMBERSHIP_FAILURE: FailureCase = FailureCase {
    stage: "membership",
    table: "LiteLLM_TeamMembership",
    team_rows: 1,
    archived_teams: 1,
    archived_keys: 1,
    token_rows: 0,
    membership_rows: 1,
    user_teams: "{team-keep}",
};

const FINAL_FAILURE: FailureCase = FailureCase {
    stage: "final",
    table: "LiteLLM_TeamTable",
    team_rows: 1,
    archived_teams: 1,
    archived_keys: 1,
    token_rows: 0,
    membership_rows: 0,
    user_teams: "{team-keep}",
};

struct Recorder(Mutex<Vec<String>>);

impl ModelEviction for Recorder {
    fn remove_catalog_entries(&self, model_ids: &BTreeSet<String>) {
        let seen = format!("catalog:{model_ids:?}");
        self.0.lock().unwrap().push(seen);
    }

    fn delete_deployment(&self, model_id: &str) {
        self.0.lock().unwrap().push(format!("router:{model_id}"));
    }
}

const MODEL_SEED: &str = r#"INSERT INTO "LiteLLM_ProxyModelTable" (model_id, model_name, litellm_params, model_info, created_by, updated_by) VALUES ('m-a', 'model_name_team-a_gpt', '{}', '{"team_id":"team-a"}', 'seed', 'seed'), ('m-b', 'model_name_team-b_gpt', '{}', '{"team_id":"team-b"}', 'seed', 'seed');"#;

#[tokio::test]
async fn postgres_model_deletion_evicts_through_the_port() {
    let db = database(MODEL_SEED).await;
    let eviction = Recorder(Mutex::new(Vec::new()));
    let models = PostgresModelDeletion {
        store: &db.store,
        cache: None,
        lock: &ModelReconcileLock::default(),
        eviction: &eviction,
    };
    models
        .delete_team_models(&[String::from("team-a")])
        .await
        .unwrap();
    assert_eq!(
        *eviction.0.lock().unwrap(),
        ["catalog:{\"m-a\"}", "router:m-a"]
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    assert_failure_effects(&ARCHIVE_FAILURE).await;
    assert_failure_effects(&KEY_FAILURE).await;
    assert_failure_effects(&MEMBERSHIP_FAILURE).await;
    assert_failure_effects(&FINAL_FAILURE).await;
}

// a sequence survives the aborted statement, so the second delete attempt is allowed
const FAIL_ONCE_SQL: &str = r#"
CREATE SEQUENCE team_delete_attempts;
CREATE FUNCTION team_delete_fail_once() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF nextval('team_delete_attempts') = 1 THEN
        RAISE EXCEPTION 'injected transient failure';
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER team_delete_fail_once_key BEFORE DELETE ON "LiteLLM_VerificationToken" FOR EACH STATEMENT EXECUTE FUNCTION team_delete_fail_once();
"#;

#[tokio::test]
async fn postgres_key_delete_retries_transient_failure() {
    let db = database(&pg_seed()).await;
    db.execute(FAIL_ONCE_SQL).await;
    let outcome = run_pg(&db, &pg_spec()).await;
    assert_eq!(outcome.status, 200);
    assert_eq!(db.scalar_i64(TOKEN_COUNT).await, 0);
    assert_eq!(
        db.scalar_i64("SELECT last_value FROM team_delete_attempts")
            .await,
        2
    );
    db.close().await;
}

fn spawn_delete_task(
    store: PostgresStore,
    invalidation: AuthInvalidation,
    started: Arc<Notify>,
) -> JoinSet<Result<(), TeamDeleteError>> {
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        started.notify_one();
        let clock = FixedClock;
        let tables = PostgresTeamDelete {
            store: &store,
            cache: &invalidation,
            clock: &clock,
            timeout: MEMBER_TX_TIMEOUT,
        };
        tables
            .delete_teams_and_resweep(&[String::from("team-a")])
            .await
    });
    tasks
}

#[tokio::test]
async fn postgres_member_add_delete_race() {
    let db = database(
        r#"INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, members_with_roles) VALUES ('team-a', 'Alias A', '[]'::jsonb);INSERT INTO "LiteLLM_UserTable" (user_id, teams) VALUES ('u1', ARRAY['team-a','team-keep']::text[]);INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id) VALUES ('u1', 'team-a');"#,
    )
    .await;
    let blocker = db.store.pool.as_ref().unwrap().get().await.unwrap();
    blocker.batch_execute("BEGIN").await.unwrap();
    blocker
        .query(TEAM_ADVISORY_LOCK_SQL, &[&"team-a"])
        .await
        .unwrap();
    blocker
        .batch_execute(
            r#"UPDATE "LiteLLM_UserTable" SET teams = array_append(teams, 'added') WHERE user_id = 'u1'"#,
        )
        .await
        .unwrap();
    let started = Arc::new(Notify::new());
    let mut tasks = spawn_delete_task(db.store.clone(), invalidation(), Arc::clone(&started));
    started.notified().await;
    sleep(Duration::from_millis(200)).await;
    assert_eq!(tasks.len(), 1);
    blocker.batch_execute("COMMIT").await.unwrap();
    let outcome = tasks.join_next().await.unwrap().unwrap();
    outcome.unwrap();
    assert_eq!(db.scalar_i64(TEAM_COUNT).await, 0);
    assert_eq!(db.scalar_i64(MEMBERSHIP_COUNT).await, 0);
    assert_eq!(
        db.scalar_text(r#"SELECT teams::text FROM "LiteLLM_UserTable" WHERE user_id = 'u1'"#)
            .await,
        "{team-keep,added}"
    );
    db.close().await;
}
