#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};

use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::sync::Mutex as AsyncMutex;

use super::{ENVIRONMENT_KWARGS, read_through_manager};
use crate::redis_connection_settings::error::RedisSettingsError;
use crate::redis_connection_settings::model::settings::{
    ClientKind, RedisConnectionSettings, RedisOverrides,
};
use crate::redis_connection_settings::resolve::resolve_redis_kwargs;

const LAZY_NAMES: [&str; 5] = [
    "REDIS_CLUSTER_NODES",
    "REDIS_SENTINEL_NODES",
    "REDIS_SENTINEL_PASSWORD",
    "REDIS_SERVICE_NAME",
    "REDIS_AZURE_AD_TOKEN",
];

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn shared(pairs: &[(&str, &str)]) -> Arc<AsyncMutex<BTreeMap<String, String>>> {
    Arc::new(AsyncMutex::new(map(pairs)))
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

fn names(listed: &[&str]) -> BTreeSet<String> {
    listed.iter().map(|name| (*name).to_owned()).collect()
}

fn eager_names() -> BTreeSet<String> {
    ENVIRONMENT_KWARGS
        .iter()
        .map(|kwarg| format!("REDIS_{}", kwarg.to_uppercase()))
        .collect()
}

fn overrides(text: &str) -> RedisOverrides {
    serde_json::from_str(text).unwrap()
}

async fn resolve(
    secrets: &LiveSecrets,
    named: &RedisOverrides,
) -> (
    BTreeMap<String, String>,
    Result<RedisConnectionSettings, RedisSettingsError>,
) {
    read_through_manager(secrets, |probe| {
        resolve_redis_kwargs(named.clone(), ClientKind::Async, probe)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn secret_reads_ask_every_eager_name_and_only_the_lazy_names_the_resolve_reaches() {
    let manager = reader(&[]);
    let secrets = live_with_reader(Arc::clone(&manager), None, shared(&[]));
    let (_copy, resolved) = resolve(&secrets, &RedisOverrides::default()).await;
    assert!(matches!(resolved, Err(RedisSettingsError::MissingTarget)));
    let mut expected = eager_names();
    expected.extend(names(&LAZY_NAMES));
    assert_eq!(reads(&manager), expected);
}

#[tokio::test]
async fn secret_reads_take_a_url_only_the_reader_holds() {
    let manager = reader(&[("REDIS_URL", "redis://cache.internal:6380")]);
    let secrets = live_with_reader(manager, None, shared(&[]));
    let (copy, resolved) = resolve(&secrets, &RedisOverrides::default()).await;
    assert_eq!(copy["REDIS_URL"], "redis://cache.internal:6380");
    let url = resolved.unwrap().url.unwrap();
    assert_eq!(url.expose_secret(), "redis://cache.internal:6380");
}

#[tokio::test]
async fn secret_reads_ask_the_manager_only_for_hosted_keys() {
    let manager = reader(&[("REDIS_PASSWORD", "manager-password")]);
    let environment = shared(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PASSWORD", "environment-password"),
    ]);
    let hosted = Some(vec!["REDIS_PASSWORD".to_owned()]);
    let secrets = live_with_reader(Arc::clone(&manager), hosted, environment);
    let (_copy, resolved) = resolve(&secrets, &RedisOverrides::default()).await;
    let settings = resolved.unwrap();
    assert_eq!(
        settings.password.unwrap().expose_secret(),
        "manager-password"
    );
    assert_eq!(settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(
        reads(&manager),
        BTreeSet::from(["REDIS_PASSWORD".to_owned()])
    );
}

#[tokio::test]
async fn secret_reads_drop_a_name_the_consulted_reader_lacks() {
    // AWS can return a successful miss, while a Vault miss raises and falls back to the environment.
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
    let secrets = LiveSecrets {
        lookup: Arc::new(lookup),
        environment: shared(&[("REDIS_HOST", "127.0.0.1")]),
    };
    let (copy, resolved) = resolve(&secrets, &RedisOverrides::default()).await;
    assert!(reads(&manager).contains("REDIS_HOST"));
    assert_eq!(copy["REDIS_USERNAME"], "managed-user");
    assert!(!copy.contains_key("REDIS_HOST"));
    assert!(matches!(resolved, Err(RedisSettingsError::MissingTarget)));
}

#[tokio::test]
async fn secret_reads_keep_the_environment_host_on_a_vault_error() {
    let manager = reader(&[]);
    let environment = shared(&[("REDIS_HOST", "127.0.0.1")]);
    let secrets = live_with_reader(Arc::clone(&manager), None, environment);
    let (copy, resolved) = resolve(&secrets, &RedisOverrides::default()).await;
    assert!(reads(&manager).contains("REDIS_HOST"));
    assert_eq!(copy["REDIS_HOST"], "127.0.0.1");
    assert_eq!(resolved.unwrap().host.as_deref(), Some("127.0.0.1"));
}

#[tokio::test]
async fn secret_reads_skip_the_lazy_names_the_overrides_name() {
    let manager = reader(&[]);
    let secrets = live_with_reader(Arc::clone(&manager), None, shared(&[]));
    let named = overrides(
        r#"{"startup_nodes": [{"host": "127.0.0.1", "port": "7000"}], "sentinel_nodes": [["127.0.0.1", "26379"]], "sentinel_password": "sentinel-secret", "service_name": "primary"}"#,
    );
    let (_copy, _resolved) = resolve(&secrets, &named).await;
    let asked = reads(&manager);
    assert!(asked.contains("REDIS_CLUSTER_NODES"));
    let named_lazy = names(&[
        "REDIS_SENTINEL_NODES",
        "REDIS_SENTINEL_PASSWORD",
        "REDIS_SERVICE_NAME",
    ]);
    assert!(asked.is_disjoint(&named_lazy), "{asked:?}");
}

#[rstest]
#[case::from_the_environment(r#"{"host": "127.0.0.1"}"#, true)]
#[case::client_id_override(r#"{"host": "127.0.0.1", "azure_client_id": "configured"}"#, false)]
#[tokio::test]
async fn secret_reads_ask_for_the_azure_names_once_azure_ad_is_on(
    #[case] text: &str,
    #[case] client_id_read: bool,
) {
    let manager = reader(&[("REDIS_AZURE_REDIS_AD_TOKEN", "true")]);
    let secrets = live_with_reader(Arc::clone(&manager), None, shared(&[]));
    let (_copy, _resolved) = resolve(&secrets, &overrides(text)).await;
    let asked = reads(&manager);
    assert_eq!(asked.contains("AZURE_CLIENT_ID"), client_id_read);
    assert!(asked.contains("AZURE_TENANT_ID"));
    assert!(asked.contains("AZURE_CLIENT_SECRET"));
    assert!(!asked.contains("REDIS_AZURE_AD_TOKEN"));
}

#[tokio::test]
async fn secret_reads_ask_for_no_azure_name_without_azure_ad() {
    let manager = reader(&[]);
    let secrets = live_with_reader(Arc::clone(&manager), None, shared(&[]));
    let (_copy, _resolved) = resolve(&secrets, &overrides(r#"{"host": "127.0.0.1"}"#)).await;
    let cloud = names(&[
        "AZURE_CLIENT_ID",
        "AZURE_TENANT_ID",
        "AZURE_CLIENT_SECRET",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
    ]);
    let asked = reads(&manager);
    assert!(asked.is_disjoint(&cloud), "{asked:?}");
}

#[rstest]
#[case::region_answered(&[("AWS_REGION", "eu-west-1")], false)]
#[case::region_missing(&[], true)]
#[tokio::test]
async fn secret_reads_ask_for_the_aws_region_in_order(
    #[case] answers: &[(&str, &str)],
    #[case] default_region_read: bool,
) {
    let manager = reader(answers);
    let secrets = live_with_reader(Arc::clone(&manager), None, shared(&[]));
    let iam = overrides(
        r#"{"host": "cache.internal", "ssl": true, "aws_iam_auth": true, "aws_iam_user_name": "user", "aws_iam_cache_name": "cache"}"#,
    );
    let (_copy, _resolved) = resolve(&secrets, &iam).await;
    let asked = reads(&manager);
    assert!(asked.contains("AWS_REGION"));
    assert_eq!(asked.contains("AWS_DEFAULT_REGION"), default_region_read);
}

#[tokio::test]
async fn secret_reads_resolve_an_os_environ_reference_through_the_reader() {
    let manager = reader(&[("CACHE_PASSWORD", "referenced-password")]);
    let secrets = live_with_reader(Arc::clone(&manager), None, shared(&[]));
    let referenced = overrides(r#"{"host": "127.0.0.1", "password": "os.environ/CACHE_PASSWORD"}"#);
    let (_copy, resolved) = resolve(&secrets, &referenced).await;
    assert!(reads(&manager).contains("CACHE_PASSWORD"));
    assert_eq!(
        resolved.unwrap().password.unwrap().expose_secret(),
        "referenced-password"
    );
}

#[tokio::test]
async fn secret_reads_land_a_boolean_answer_as_text() {
    let manager = reader(&[("REDIS_SSL", "True")]);
    let secrets = live_with_reader(manager, None, shared(&[]));
    let (copy, resolved) = resolve(&secrets, &overrides(r#"{"host": "127.0.0.1"}"#)).await;
    assert_eq!(copy["REDIS_SSL"], "true");
    assert_eq!(resolved.unwrap().ssl, Some(true));
}

#[tokio::test]
async fn secret_reads_see_a_value_written_after_the_clone() {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: shared(&[]),
    };
    let cloned = secrets.clone();
    secrets
        .environment
        .lock()
        .await
        .insert("REDIS_HOST".to_owned(), "late.internal".to_owned());
    let (copy, resolved) = resolve(&cloned, &RedisOverrides::default()).await;
    assert_eq!(copy["REDIS_HOST"], "late.internal");
    assert_eq!(resolved.unwrap().host.as_deref(), Some("late.internal"));
}

#[tokio::test]
async fn secret_reads_name_the_variable_a_lookup_failed_on() {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: shared(&[]),
    };
    let referenced =
        overrides(r#"{"host": "127.0.0.1", "password": "os.environ/oidc/no-audience"}"#);
    let error = read_through_manager(&secrets, |probe| {
        resolve_redis_kwargs(referenced.clone(), ClientKind::Async, probe)
    })
    .await
    .unwrap_err();
    let RedisSettingsError::SecretRead { name, .. } = &error else {
        panic!("a secret read error, got {error}");
    };
    assert_eq!(name, "oidc/no-audience");
    assert!(error.to_string().contains("oidc/no-audience"));
}
