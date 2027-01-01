use std::collections::BTreeMap;
use std::error::Error as _;
use std::time::Duration;

use super::reported;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_reencryption::outcome::MigrationOutcome;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, OsNonces, StoredCipher, StoredValue, decrypt_if_encrypted_with,
};
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use tokio::time::error::Elapsed;

use super::super::migrations::{Operation, RotationOutcome};
use super::super::settings::StartupMasterKey;
use super::super::{DatabaseStepError, run_migrations, settings};
use super::support::capture_logs;
use super::{CONFIG_TABLE, ConfigDatabase, environment_map, execute_sql, load_config, query_value};

const INSERT_ROTATION_ROW: &str = r#"INSERT INTO "LiteLLM_Config" ("param_name", "param_value") VALUES ('rotation_probe', $1::text::jsonb)"#;
const SELECT_ROTATION_ROW: &str =
    r#"SELECT "param_value"::text FROM "LiteLLM_Config" WHERE "param_name" = $1"#;

#[derive(Deserialize)]
struct StoredRow {
    value: String,
}

fn x_salsa_cipher() -> StoredCipher<OsNonces, TracingDiagnostics> {
    StoredCipher {
        settings: CipherSettings {
            signing_key: None,
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

fn ciphertext_for(secret: &str) -> String {
    let key = SecretString::from(secret);
    let sealed = x_salsa_cipher()
        .encrypt_value(
            StoredValue::<()>::Text(SecretString::from("rotated-secret")),
            Some(&key),
        )
        .unwrap();
    let StoredValue::Text(text) = sealed else {
        panic!("a text value stays text");
    };
    text.expose_secret().to_owned()
}

fn decrypted(sealed: &str, key: &str) -> Option<String> {
    let secret = SecretString::from(key);
    decrypt_if_encrypted_with(sealed, &secret).map(|plain| plain.expose_secret().to_owned())
}

async fn seeded_rotation_database() -> (ConfigDatabase, String) {
    let database = ConfigDatabase::open(vec![CONFIG_TABLE.to_owned()]).await;
    let previous = String::from("previous-key");
    let ciphertext = ciphertext_for(&previous);
    let json_text = format!(r#"{{"value":"{ciphertext}"}}"#);
    execute_sql(&database.handle.store, INSERT_ROTATION_ROW, &[&json_text]).await;
    (database, previous)
}

async fn migrated_value(database: &ConfigDatabase) -> String {
    let stored: String = query_value(
        &database.handle.store,
        SELECT_ROTATION_ROW,
        "rotation_probe",
    )
    .await;
    let row: StoredRow = serde_json::from_str(&stored).unwrap();
    row.value
}

#[tokio::test]
async fn effective_master_key_falls_back_to_environment() {
    let config = load_config("", &[]);
    let unset = BTreeMap::new();
    assert!(
        settings::effective_master_key(&config, &unset, &SecretLookup::environment_only())
            .await
            .unwrap()
            .is_none()
    );

    let numeric = environment_map(&[("LITELLM_MASTER_KEY", "1")]);
    assert_eq!(
        settings::effective_master_key(&config, &numeric, &SecretLookup::environment_only())
            .await
            .unwrap()
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("1")
    );
    let present = environment_map(&[("LITELLM_MASTER_KEY", "env-key")]);
    assert_eq!(
        settings::effective_master_key(&config, &present, &SecretLookup::environment_only())
            .await
            .unwrap()
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("env-key")
    );
}

#[tokio::test]
async fn boolean_values_do_not_supply_a_master_key() {
    let config = load_config("", &[]);
    let enabled = environment_map(&[("LITELLM_MASTER_KEY", "true")]);
    assert!(
        settings::effective_master_key(&config, &enabled, &SecretLookup::environment_only())
            .await
            .unwrap()
            .is_none()
    );
    let disabled = environment_map(&[("LITELLM_MASTER_KEY", "false")]);
    assert!(
        settings::effective_master_key(&config, &disabled, &SecretLookup::environment_only())
            .await
            .unwrap()
            .is_none()
    );
    let spaced = environment_map(&[("LITELLM_MASTER_KEY", " TRUE ")]);
    assert!(
        settings::effective_master_key(&config, &spaced, &SecretLookup::environment_only())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn effective_master_key_prefers_the_configured_key() {
    let configured = load_config("general_settings:\n  master_key: configured-key\n", &[]);
    let environment = environment_map(&[("LITELLM_MASTER_KEY", "env-key")]);
    let resolved = settings::effective_master_key(
        &configured,
        &environment,
        &SecretLookup::environment_only(),
    )
    .await
    .unwrap();
    assert_eq!(
        resolved.as_ref().map(ExposeSecret::expose_secret),
        Some("configured-key")
    );

    let nulled = load_config("general_settings:\n  master_key: null\n", &[]);
    let null_resolved =
        settings::effective_master_key(&nulled, &environment, &SecretLookup::environment_only())
            .await
            .unwrap();
    assert!(null_resolved.is_none());

    let empty = load_config("general_settings:\n  master_key: ''\n", &[]);
    let empty_resolved =
        settings::effective_master_key(&empty, &environment, &SecretLookup::environment_only())
            .await
            .unwrap();
    assert_eq!(
        empty_resolved.as_ref().map(ExposeSecret::expose_secret),
        Some("")
    );
}

#[test]
fn outage_tolerated_reads_the_availability_policy() {
    let default_config = load_config("", &[]);
    assert!(!settings::outage_tolerated(&default_config));

    let enabled = load_config(
        "general_settings:\n  allow_requests_on_db_unavailable: true\n",
        &[],
    );
    assert!(settings::outage_tolerated(&enabled));
    let disabled = load_config(
        "general_settings:\n  allow_requests_on_db_unavailable: false\n",
        &[],
    );
    assert!(!settings::outage_tolerated(&disabled));

    let text_true = load_config(
        "general_settings:\n  allow_requests_on_db_unavailable: \" TRUE \"\n",
        &[],
    );
    assert!(settings::outage_tolerated(&text_true));
    let text_false = load_config(
        "general_settings:\n  allow_requests_on_db_unavailable: \"false\"\n",
        &[],
    );
    assert!(!settings::outage_tolerated(&text_false));
    let unsupported = load_config(
        "general_settings:\n  allow_requests_on_db_unavailable: [true]\n",
        &[],
    );
    assert!(!settings::outage_tolerated(&unsupported));
}

#[tokio::test]
async fn health_check_disabled_reads_the_environment_flag() {
    let lookup_name = "DISABLE_PRISMA_HEALTH_CHECK_ON_STARTUP";
    let config = load_config("", &[]);
    let lookup = SecretLookup::environment_only();
    let disabled_flag = async |env| {
        settings::startup_secrets(&config, env, &lookup, StartupMasterKey::Resolve)
            .await
            .unwrap()
            .health_check_disabled
    };
    let unset = BTreeMap::new();
    assert!(!disabled_flag(&unset).await);
    let enabled = environment_map(&[(lookup_name, "true")]);
    assert!(disabled_flag(&enabled).await);
    let spaced = environment_map(&[(lookup_name, " TRUE ")]);
    assert!(disabled_flag(&spaced).await);
    let disabled = environment_map(&[(lookup_name, "false")]);
    assert!(!disabled_flag(&disabled).await);
    let numeric = environment_map(&[(lookup_name, "1")]);
    assert!(!disabled_flag(&numeric).await);
    let blank = environment_map(&[(lookup_name, "")]);
    assert!(!disabled_flag(&blank).await);
}

#[test]
fn environment_url_ignores_empty_values() {
    let empty = BTreeMap::new();
    assert!(settings::environment_url(&empty, "DATABASE_URL").is_none());
    let blank = environment_map(&[("DATABASE_URL", "")]);
    assert!(settings::environment_url(&blank, "DATABASE_URL").is_none());
    let present = environment_map(&[("DATABASE_URL", "postgres://host/db")]);
    assert_eq!(
        settings::environment_url(&present, "DATABASE_URL")
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("postgres://host/db")
    );
}

fn coordination_block() -> ConfigValue {
    let node = ConfigObject::from([
        ("host".to_owned(), ConfigValue::Text("node-a".to_owned())),
        (
            "port".to_owned(),
            ConfigValue::Number(serde_json::Number::from(6381_i64)),
        ),
    ]);
    let block = ConfigObject::from([
        ("host".to_owned(), ConfigValue::Text("127.0.0.1".to_owned())),
        (
            "port".to_owned(),
            ConfigValue::Number(serde_json::Number::from(6380_i64)),
        ),
        ("ssl".to_owned(), ConfigValue::Bool(true)),
        ("sentinel_password".to_owned(), ConfigValue::Null),
        (
            "startup_nodes".to_owned(),
            ConfigValue::List(vec![ConfigValue::Object(node)]),
        ),
    ]);
    ConfigValue::Object(block)
}

fn coordination_config() -> Config {
    let mut config = load_config("", &[]);
    let general = ConfigObject::from([
        ("coordination_redis".to_owned(), coordination_block()),
        (
            "use_redis_transaction_buffer".to_owned(),
            ConfigValue::Bool(true),
        ),
    ]);
    let litellm = ConfigObject::from([(
        "enable_redis_auth_cache".to_owned(),
        ConfigValue::Bool(true),
    )]);
    let values = ConfigObject::from([
        ("general_settings".to_owned(), ConfigValue::Object(general)),
        ("litellm_settings".to_owned(), ConfigValue::Object(litellm)),
    ]);
    config.document.values = values;
    config
}

fn assert_coordination_block(value: &JsonValue) {
    assert_eq!(
        value.get("host").and_then(JsonValue::as_str),
        Some("127.0.0.1")
    );
    assert_eq!(value.get("port").and_then(JsonValue::as_i64), Some(6380));
    assert_eq!(value.get("ssl").and_then(JsonValue::as_bool), Some(true));
    assert!(
        value
            .get("sentinel_password")
            .is_some_and(JsonValue::is_null)
    );
    let nodes = value
        .get("startup_nodes")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(
        nodes[0].get("host").and_then(JsonValue::as_str),
        Some("node-a")
    );
    assert_eq!(nodes[0].get("port").and_then(JsonValue::as_i64), Some(6381));
}

#[test]
fn coordination_settings_converts_document_values() {
    let config = coordination_config();
    let coordination = settings::coordination_settings(&config).unwrap();
    assert_eq!(
        coordination.general_settings.use_redis_transaction_buffer,
        Some(BoolOrText::Bool(true))
    );
    assert_eq!(
        coordination.litellm_settings.enable_redis_auth_cache,
        Some(true)
    );
    let block = coordination.general_settings.coordination_redis.unwrap();
    assert_coordination_block(&block.value);
}

#[test]
fn coordination_settings_reports_an_invalid_document() {
    let mut config = load_config("", &[]);
    let litellm = ConfigObject::from([(
        "enable_redis_auth_cache".to_owned(),
        ConfigValue::Text("yes".to_owned()),
    )]);
    let values =
        ConfigObject::from([("litellm_settings".to_owned(), ConfigValue::Object(litellm))]);
    config.document.values = values;
    let error = settings::coordination_settings(&config).unwrap_err();
    assert!(matches!(error, DatabaseStepError::Redis(_)));
    assert!(
        error
            .to_string()
            .contains("the coordination Redis selection failed")
    );
}

#[tokio::test]
async fn run_migrations_reencrypts_with_environment_master_key() {
    let (database, previous_key) = seeded_rotation_database().await;
    let lookup = [("LITELLM_MIGRATE_FROM_MASTER_KEY", previous_key.as_str())];
    let config = load_config(
        "general_settings:\n  allow_requests_on_db_unavailable: true\n",
        &lookup,
    );
    let environment = environment_map(&[
        ("LITELLM_MASTER_KEY", "os.environ/NEW_KEY"),
        ("NEW_KEY", "env-current-key"),
        ("LITELLM_MIGRATE_FROM_MASTER_KEY", previous_key.as_str()),
    ]);
    let key = settings::startup_secrets(
        &config,
        &environment,
        &SecretLookup::environment_only(),
        StartupMasterKey::Resolve,
    )
    .await
    .unwrap()
    .master_key;
    let outcome = run_migrations(&database.handle, &config, key.as_ref())
        .await
        .unwrap();
    assert!(matches!(
        outcome.map(reported),
        Some(MigrationOutcome::Migrated {
            migrated: 1,
            remaining: 0
        })
    ));
    let sealed = migrated_value(&database).await;
    assert_eq!(
        decrypted(&sealed, "env-current-key").as_deref(),
        Some("rotated-secret")
    );
    assert!(decrypted(&sealed, "os.environ/NEW_KEY").is_none());
    assert!(decrypted(&sealed, &previous_key).is_none());
    database.close().await;
}

#[tokio::test]
async fn run_migrations_prefers_the_configured_master_key() {
    let (database, previous_key) = seeded_rotation_database().await;
    let lookup = [("LITELLM_MIGRATE_FROM_MASTER_KEY", previous_key.as_str())];
    let config = load_config("general_settings:\n  master_key: configured-key\n", &lookup);
    let environment = environment_map(&[
        ("LITELLM_MASTER_KEY", "os.environ/NEW_KEY"),
        ("NEW_KEY", "env-current-key"),
        ("LITELLM_MIGRATE_FROM_MASTER_KEY", previous_key.as_str()),
    ]);
    let key = settings::startup_secrets(
        &config,
        &environment,
        &SecretLookup::environment_only(),
        StartupMasterKey::Resolve,
    )
    .await
    .unwrap()
    .master_key;
    let outcome = run_migrations(&database.handle, &config, key.as_ref())
        .await
        .unwrap();
    assert!(matches!(
        outcome.map(reported),
        Some(MigrationOutcome::Migrated {
            migrated: 1,
            remaining: 0
        })
    ));
    let sealed = migrated_value(&database).await;
    assert_eq!(
        decrypted(&sealed, "configured-key").as_deref(),
        Some("rotated-secret")
    );
    assert!(decrypted(&sealed, "env-current-key").is_none());
    assert!(decrypted(&sealed, "os.environ/NEW_KEY").is_none());
    assert!(decrypted(&sealed, &previous_key).is_none());
    database.close().await;
}

#[tokio::test]
async fn locked_rotation_row_times_out_and_never_commits() {
    let (database, previous) = seeded_rotation_database().await;
    let config = load_config(
        "general_settings:\n  master_key: current\n  allow_requests_on_db_unavailable: true\n",
        &[("LITELLM_MIGRATE_FROM_MASTER_KEY", previous.as_str())],
    );
    let mut blocker = database.handle.store.session().await.unwrap();
    let tx = blocker.transaction().await.unwrap();
    tx.batch_execute(r#"SELECT * FROM "LiteLLM_Config" FOR UPDATE"#)
        .await
        .unwrap();
    let result = run_migrations(
        &database.handle,
        &config,
        config.general_settings.master_key.as_ref(),
    )
    .await
    .unwrap();
    let Some(RotationOutcome::TimedOut(deadline)) = result else {
        panic!("expected a typed statement deadline");
    };
    assert!(matches!(deadline.operation, Operation::Write));
    assert_eq!(deadline.limit, Duration::from_secs(8));
    assert!(
        deadline
            .source()
            .unwrap()
            .downcast_ref::<Elapsed>()
            .is_some()
    );
    // A failed rotation discards its modified session, leaving only the blocker.
    assert_eq!(database.pool.status().size, 1);
    tx.rollback().await.unwrap();
    drop(blocker);
    let unchanged = migrated_value(&database).await;
    assert_eq!(
        decrypted(&unchanged, &previous).as_deref(),
        Some("rotated-secret")
    );
    database.close().await;
}

#[tokio::test]
async fn rotation_commits_each_replacement_before_reporting_success() {
    let (database, previous) = seeded_rotation_database().await;
    let config = load_config(
        "general_settings:\n  master_key: current\n",
        &[("LITELLM_MIGRATE_FROM_MASTER_KEY", previous.as_str())],
    );
    let key = config.general_settings.master_key.as_ref();
    prepare_deferred_failure(&database).await;
    let (logs, _guard) = capture_logs();
    let error = run_migrations(&database.handle, &config, key)
        .await
        .unwrap_err();
    assert!(matches!(error, DatabaseStepError::StoredValues { .. }));
    let text = logs.contents();
    assert!(text.contains("Keep LITELLM_MIGRATE_FROM_MASTER_KEY set"));
    assert!(!text.contains("You may now delete"));
    assert!(!text.contains("Done re-encrypting"));
    assert_only_one_changed(&database).await;
    let resumed = run_migrations(&database.handle, &config, key)
        .await
        .unwrap();
    assert!(matches!(
        resumed.map(reported),
        Some(MigrationOutcome::Migrated {
            migrated: 1,
            remaining: 0
        })
    ));
    assert!(logs.contents().contains("Done re-encrypting 1"));
    database.close().await;
}

async fn prepare_deferred_failure(database: &ConfigDatabase) {
    let client = database.handle.store.session().await.unwrap();
    client
        .batch_execute(
            r#"
        INSERT INTO "LiteLLM_Config" SELECT 'second', param_value FROM "LiteLLM_Config";
        CREATE SEQUENCE changes;
        CREATE FUNCTION reject_second() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF nextval('changes') = 2 THEN RAISE EXCEPTION 'deferred failure'; END IF;
            RETURN NEW;
        END $$;
        CREATE CONSTRAINT TRIGGER fail_second AFTER UPDATE ON "LiteLLM_Config"
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_second();
    "#,
        )
        .await
        .unwrap();
}

async fn assert_only_one_changed(database: &ConfigDatabase) {
    let client = database.handle.store.session().await.unwrap();
    let distinct: i64 = client
        .query_one(
            r#"SELECT count(DISTINCT param_value) FROM "LiteLLM_Config""#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(distinct, 2);
    drop(client);
}
