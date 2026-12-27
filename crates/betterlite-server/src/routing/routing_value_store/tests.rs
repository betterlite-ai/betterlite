#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_redis::redis_connection_settings::secret_reads::ENVIRONMENT_KWARGS;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use secrecy::ExposeSecret as _;
use tokio::sync::Mutex as AsyncMutex;

use super::apply_store_environment;

const ROUTER_REDIS: &str = "router_settings:\n  redis_host: 127.0.0.1\n  redis_port: 6379\n";

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn config(source: &str, load: &[(&str, &str)]) -> Config {
    ConfigLoader { lookup: map(load) }.load(source).unwrap()
}

fn reader(pairs: &[(&str, &str)]) -> Arc<RecordingReader> {
    let reader = RecordingReader::default();
    *reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = map(pairs);
    Arc::new(reader)
}

fn reads(reader: &RecordingReader) -> BTreeSet<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect()
}

fn store_value(config: &Config, name: &str) -> Option<String> {
    config
        .sections
        .routing_state_store
        .redis_environment
        .get(name)
        .map(|value| value.expose_secret().to_owned())
}

#[tokio::test]
async fn store_environment_takes_the_managers_password_and_asks_every_kwarg_name() {
    let manager = reader(&[("REDIS_PASSWORD", "manager-password")]);
    let live = Arc::new(AsyncMutex::new(map(&[])));
    let secrets = live_with_reader(Arc::clone(&manager), None, live);
    let mut loaded = config(ROUTER_REDIS, &[]);
    apply_store_environment(&mut loaded, &secrets)
        .await
        .unwrap();
    assert_eq!(
        store_value(&loaded, "REDIS_PASSWORD").as_deref(),
        Some("manager-password")
    );
    let eager: BTreeSet<String> = ENVIRONMENT_KWARGS
        .iter()
        .map(|kwarg| format!("REDIS_{}", kwarg.to_uppercase()))
        .collect();
    assert!(reads(&manager).is_superset(&eager));
}

#[tokio::test]
async fn store_environment_without_a_redis_target_reads_nothing() {
    let manager = reader(&[("REDIS_PASSWORD", "manager-password")]);
    let live = Arc::new(AsyncMutex::new(map(&[("REDIS_PASSWORD", "load-password")])));
    let secrets = live_with_reader(Arc::clone(&manager), None, live);
    let mut loaded = config(
        "router_settings: {}\n",
        &[("REDIS_PASSWORD", "load-password")],
    );
    let before = loaded
        .sections
        .routing_state_store
        .redis_environment
        .clone();
    apply_store_environment(&mut loaded, &secrets)
        .await
        .unwrap();
    assert!(reads(&manager).is_empty());
    let after = &loaded.sections.routing_state_store.redis_environment;
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        store_value(&loaded, "REDIS_PASSWORD").as_deref(),
        Some("load-password")
    );
}

#[tokio::test]
async fn store_environment_drops_a_password_the_consulted_reader_lacks() {
    // AWS can return a successful miss. Vault turns a missing secret into an error.
    let manager = reader(&[("REDIS_USERNAME", "managed-user")]);
    let lookup = SecretLookup::environment_only();
    *lookup.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client: SecretManagerClient::AwsSecretManager(Arc::<RecordingReader>::clone(&manager)),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::AwsSecretManager),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }));
    let environment = [("REDIS_PASSWORD", "environment-password")];
    let secrets = LiveSecrets {
        lookup: Arc::new(lookup),
        environment: Arc::new(AsyncMutex::new(map(&environment))),
    };
    let mut loaded = config(ROUTER_REDIS, &environment);
    apply_store_environment(&mut loaded, &secrets)
        .await
        .unwrap();
    assert!(reads(&manager).contains("REDIS_PASSWORD"));
    assert_eq!(store_value(&loaded, "REDIS_PASSWORD"), None);
    assert_eq!(
        store_value(&loaded, "REDIS_USERNAME").as_deref(),
        Some("managed-user")
    );
}

#[tokio::test]
async fn store_environment_uses_the_live_password_on_a_vault_error() {
    let manager = reader(&[]);
    let live = Arc::new(AsyncMutex::new(map(&[("REDIS_PASSWORD", "live-password")])));
    let secrets = live_with_reader(Arc::clone(&manager), None, live);
    let mut loaded = config(ROUTER_REDIS, &[("REDIS_PASSWORD", "load-password")]);
    apply_store_environment(&mut loaded, &secrets)
        .await
        .unwrap();
    assert!(reads(&manager).contains("REDIS_PASSWORD"));
    assert_eq!(
        store_value(&loaded, "REDIS_PASSWORD").as_deref(),
        Some("live-password")
    );
}

#[tokio::test]
async fn store_environment_keeps_other_variables_out_of_the_section() {
    let manager = reader(&[]);
    let live = Arc::new(AsyncMutex::new(map(&[("OPENAI_API_KEY", "sk-live-map")])));
    let secrets = live_with_reader(Arc::clone(&manager), None, live);
    let mut loaded = config(ROUTER_REDIS, &[]);
    apply_store_environment(&mut loaded, &secrets)
        .await
        .unwrap();
    assert_eq!(store_value(&loaded, "OPENAI_API_KEY"), None);
    assert!(!reads(&manager).contains("OPENAI_API_KEY"));
}

#[tokio::test]
async fn store_environment_reads_a_value_written_after_the_clone() {
    let manager = reader(&[]);
    let live = Arc::new(AsyncMutex::new(map(&[])));
    let secrets = live_with_reader(
        Arc::clone(&manager),
        Some(vec!["REDIS_PASSWORD".to_owned()]),
        live,
    );
    let handed = secrets.clone();
    secrets
        .environment
        .lock()
        .await
        .insert("REDIS_USERNAME".to_owned(), "late-user".to_owned());
    let mut loaded = config(ROUTER_REDIS, &[]);
    apply_store_environment(&mut loaded, &handed).await.unwrap();
    assert_eq!(
        store_value(&loaded, "REDIS_USERNAME").as_deref(),
        Some("late-user")
    );
}
