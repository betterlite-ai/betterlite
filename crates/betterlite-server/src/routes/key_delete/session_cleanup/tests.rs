#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::{cleanup_tick, install};
use crate::app::spend::cli_writer_store;
use crate::routes::key_delete::deps::build;
use crate::routes::tests::{state_for, state_over};
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

const ENABLED: &str = "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED";
const SEED_KEYS_SQL: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "team_id", "expires", "models") VALUES ('hash-expired', 'litellm-dashboard', (NOW() AT TIME ZONE 'UTC') - INTERVAL '1 day', ARRAY[]::TEXT[]), ('hash-live', 'litellm-dashboard', (NOW() AT TIME ZONE 'UTC') + INTERVAL '1 day', ARRAY[]::TEXT[]), ('hash-other-team', 'team-a', (NOW() AT TIME ZONE 'UTC') - INTERVAL '1 day', ARRAY[]::TEXT[])"#;
const TOKENS_SQL: &str = r#"SELECT "token" FROM "LiteLLM_VerificationToken" ORDER BY "token""#;
const AUDIT_ROWS_SQL: &str = r#"SELECT "action", "object_id" FROM "LiteLLM_AuditLog""#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn enabled_config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::from([(ENABLED.to_owned(), String::from("true"))]),
    }
    .load(yaml)
    .unwrap()
}

#[tokio::test]
async fn session_cleanup_deletes_an_expired_dashboard_key() {
    let url = Environment::parse_from(["session-cleanup-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let config = enabled_config(&format!(
        "general_settings:\n  master_key: secret-master-key\n  database_url: {}\nlitellm_settings:\n  store_audit_logs: true\n",
        fixture.options.url.expose_secret()
    ));
    let store = cli_writer_store(&state_for(&config)).expect("the writer store builds");
    let state = state_over(&config, Some(RoutedStores::writer_only(Arc::clone(&store))));
    let tasks = TaskTracker::new();
    let _parts = AuditSinkSlot::parts_with_tracker(&state, &tasks);
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let client = store.session().await.unwrap();
    client.batch_execute(SEED_KEYS_SQL).await.unwrap();
    drop(client);
    let deps = build(&state);
    cleanup_tick(&state, &deps)
        .expect("the delete ports build over the database")
        .run()
        .await;
    tasks.close();
    tasks.wait().await;
    let reader = store.session().await.unwrap();
    let tokens: Vec<String> = reader
        .query(TOKENS_SQL, &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get::<_, String>(0))
        .collect();
    assert_eq!(tokens, ["hash-live", "hash-other-team"]);
    let audits = reader.query(AUDIT_ROWS_SQL, &[]).await.unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].get::<_, String>(0), "deleted");
    assert_eq!(audits[0].get::<_, String>(1), "hash-expired");
    drop(reader);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn session_cleanup_installs_nothing_when_disabled() {
    let state = state_for(&shared_config());
    let deps = build(&state);
    let tasks = TaskTracker::new();
    install(&state, &deps, &tasks, &CancellationToken::new());
    assert!(tasks.is_empty());
}

#[tokio::test]
async fn session_cleanup_installs_one_loop_when_enabled() {
    let state = state_for(&enabled_config(
        "general_settings:\n  master_key: secret-master-key\n  database_url: postgresql://betterlite:betterlite@127.0.0.1:5432/betterlite\n",
    ));
    let deps = build(&state);
    let tasks = TaskTracker::new();
    let shutdown = CancellationToken::new();
    install(&state, &deps, &tasks, &shutdown);
    assert_eq!(tasks.len(), 1);
    shutdown.cancel();
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn session_cleanup_locks_with_the_shared_spend_lock() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let deps = build(&state);
    let tick = cleanup_tick(&state, &deps).expect("the delete ports build");
    assert!(std::ptr::addr_eq(
        tick.lock.manager,
        Arc::as_ptr(&state.shared.model_sync.spend_lock)
    ));
}
