#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::loader::{ConfigLoader, EnvironmentLookup, parse_view};
use betterlite_config::sections::Section as _;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::secret_manager_bootstrap::Raw as BootstrapRaw;
use betterlite_config::sections::secret_manager_bootstrap::Settings as BootstrapSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::custom_interface::CustomParams;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_server_management::python_hooks::PythonHooks;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::{TempDir, tempdir};

use super::{RawSecretManager, RawSecretManagerError};
use crate::config_boot::error::ConfigBootError;
use crate::config_boot::test_support::{capture_logs, config_from_yaml, secret_lookup};

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn project(source: &str, lookup: &BTreeMap<String, String>) -> BootstrapSettings {
    let (raw, _ignored) = parse_view::<BootstrapRaw>(source).unwrap();
    raw.convert(lookup).unwrap()
}

fn project_map(config: &ConfigMap) -> BootstrapSettings {
    let value = JsonValue::Object(config.clone().into_iter().collect());
    let raw = serde_json::from_value::<BootstrapRaw>(value).unwrap();
    raw.convert(&BTreeMap::<String, String>::new()).unwrap()
}

async fn initialize_with(
    state: &mut RawSecretManager,
    source: &str,
    environment: &BTreeMap<String, String>,
) {
    let projection = project(source, environment);
    state
        .initialize(&projection, None, environment, None)
        .await
        .unwrap();
}

const CUSTOM_MANAGER_BASE: &str = r#"class CustomSecretManager:
    def __init__(self, secret_manager_name=None, **kwargs):
        self.secret_manager_name = (
            "custom_secret_manager" if secret_manager_name is None else secret_manager_name
        )
"#;

const CUSTOM_MANAGER_MODULE: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
        return self.sync_read_secret(secret_name, optional_params)

    def sync_read_secret(self, secret_name, optional_params=None, timeout=None):
        with open(__MARKER__, "a") as marker:
            marker.write(secret_name + "\n")
        if secret_name == "ORACLE_KEY":
            return "sk-python-oracle"
        return None
"#;

const CUSTOM_SETTINGS: &str = "general_settings:\n  key_management_system: custom\n  key_management_settings:\n    custom_secret_manager: custom_manager.Manager\n";

const CUSTOM_WRITE_ONLY_SETTINGS: &str = "general_settings:\n  key_management_system: custom\n  key_management_settings:\n    custom_secret_manager: custom_manager.Manager\n    access_mode: write_only\n";

fn custom_workspace(module: &str) -> (TempDir, PathBuf, PathBuf) {
    let directory = tempdir().unwrap();
    let config_path = directory.path().join("config.yaml");
    fs::write(&config_path, "model_list: []\n").unwrap();
    let package = directory.path().join("betterlite").join("integrations");
    fs::create_dir_all(&package).unwrap();
    fs::write(directory.path().join("betterlite/__init__.py"), "").unwrap();
    fs::write(
        directory.path().join("betterlite/integrations/__init__.py"),
        "",
    )
    .unwrap();
    fs::write(
        package.join("custom_secret_manager.py"),
        CUSTOM_MANAGER_BASE,
    )
    .unwrap();
    let marker = directory.path().join("calls.txt");
    let marker_path = marker.to_str().unwrap();
    let marker_literal = format!("{marker_path:?}");
    fs::write(
        directory.path().join("custom_manager.py"),
        module.replace("__MARKER__", &marker_literal),
    )
    .unwrap();
    (directory, config_path, marker)
}

async fn load_custom_state(
    source: &str,
    environment: &BTreeMap<String, String>,
) -> (TempDir, PathBuf, RawSecretManager) {
    let (directory, config_path, marker) = custom_workspace(CUSTOM_MANAGER_MODULE);
    let projection = project(source, environment);
    let hooks = Arc::new(PythonHooks::new(Some(config_path.clone())));
    let mut state = RawSecretManager {
        lookup: secret_lookup(None),
        settings: None,
        python_hooks: hooks,
    };
    state
        .initialize(&projection, Some(&config_path), environment, None)
        .await
        .unwrap();
    (directory, marker, state)
}

#[tokio::test]
async fn python_custom_reads_through_installed_manager() {
    let environment = env(&[("ORACLE_KEY", "from-environment")]);
    let (_directory, marker, state) = load_custom_state(CUSTOM_SETTINGS, &environment).await;
    let value = state
        .lookup
        .get_secret(&environment, "os.environ/ORACLE_KEY", None)
        .await
        .unwrap();
    let Some(SecretValue::Text(secret)) = value else {
        panic!("expected the manager's text secret");
    };
    assert_eq!(secret.expose_secret(), "sk-python-oracle");
    assert_eq!(fs::read_to_string(&marker).unwrap(), "ORACLE_KEY\n");
}

#[tokio::test]
async fn python_custom_none_answer_reads_environment() {
    let environment = env(&[("ENV_ONLY", "env-value")]);
    let (_directory, marker, state) = load_custom_state(CUSTOM_SETTINGS, &environment).await;
    let value = state
        .lookup
        .get_secret(&environment, "os.environ/ENV_ONLY", None)
        .await
        .unwrap();
    let Some(SecretValue::Text(secret)) = value else {
        panic!("expected the environment text secret");
    };
    assert_eq!(secret.expose_secret(), "env-value");
    assert_eq!(fs::read_to_string(&marker).unwrap(), "ENV_ONLY\n");
}

#[tokio::test]
async fn python_custom_write_only_access_reads_environment_without_manager() {
    let environment = env(&[("ORACLE_KEY", "from-environment")]);
    let (_directory, marker, state) =
        load_custom_state(CUSTOM_WRITE_ONLY_SETTINGS, &environment).await;
    let value = state
        .lookup
        .get_secret(&environment, "os.environ/ORACLE_KEY", None)
        .await
        .unwrap();
    let Some(SecretValue::Text(secret)) = value else {
        panic!("expected the environment text secret");
    };
    assert_eq!(secret.expose_secret(), "from-environment");
    assert!(!marker.exists());
}

fn primary_secret_name(state: &RawSecretManager) -> Option<&str> {
    let settings = state.settings.as_ref()?;
    settings.primary_secret_name.as_deref()
}

fn snapshot(state: &RawSecretManager) -> Option<Arc<ManagerState>> {
    state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

struct RecordingReader {
    reads: Arc<Mutex<Vec<String>>>,
    value: &'static str,
}

impl ManagerSecretReader for RecordingReader {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            self.reads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(secret_name.to_owned());
            Some(SecretString::from(self.value))
        })
    }
}

fn recording_manager(client: Arc<dyn ManagerSecretReader>) -> ManagerState {
    ManagerState {
        client: SecretManagerClient::Vault(client),
        settings: Some(SecretManagerSettings {
            primary_secret_name: None,
            optional_params: CustomParams::new(),
        }),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        // the credential is the only managed key, so every other name must fall through to the environment
        hosted_keys: Some(vec![String::from("MODEL_KEY")]),
        writer: None,
    }
}

struct StagedLookup<'state> {
    secrets: &'state SecretLookup,
    environment: &'state BTreeMap<String, String>,
}

impl EnvironmentLookup for StagedLookup<'_> {
    async fn lookup(&self, name: &str) -> Option<String> {
        self.secrets
            .get_secret_str(self.environment, name, None)
            .await
            .ok()
            .flatten()
            .map(|secret| secret.expose_secret().to_owned())
    }
}

// a Vault read needs its server, so the staged load is served from the recording reader instead
fn staged_load_with(
    state: &RawSecretManager,
    source: &str,
    environment: &BTreeMap<String, String>,
    value: &'static str,
) -> (Option<String>, Vec<String>) {
    let reads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let client: Arc<dyn ManagerSecretReader> = Arc::new(RecordingReader {
        reads: Arc::clone(&reads),
        value,
    });
    *state
        .lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(recording_manager(client)));
    let config = ConfigLoader {
        lookup: StagedLookup {
            secrets: &state.lookup,
            environment,
        },
    }
    .load(source)
    .unwrap();
    let api_key = config.model_list[0]
        .litellm_params
        .api_key
        .as_ref()
        .map(secrecy::ExposeSecret::expose_secret)
        .map(str::to_owned);
    let recorded = reads.lock().unwrap_or_else(PoisonError::into_inner).clone();
    (api_key, recorded)
}

#[tokio::test]
async fn absent_system_noop() {
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let projection = project(
        "general_settings:\n  key_management_settings:\n    hosted_keys: [token]\n",
        &env(&[]),
    );
    state
        .initialize(&projection, None, &env(&[]), None)
        .await
        .unwrap();
    let current = state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(current.is_none());
    assert!(state.settings.is_none());
    let numeric = project("general_settings:\n  key_management_system: 5\n", &env(&[]));
    state
        .initialize(&numeric, None, &env(&[]), None)
        .await
        .unwrap();
    let after_numeric = state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(after_numeric.is_none());
}

#[tokio::test]
async fn system_from_environment() {
    let environment = env(&[("KMS", "hashicorp_vault"), ("HCP_VAULT_TOKEN", "token")]);
    let projection = project(
        "general_settings:\n  key_management_system: os.environ/KMS\n",
        &environment,
    );
    assert_eq!(
        projection.key_management_system.as_deref(),
        Some("os.environ/KMS")
    );
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    state
        .initialize(&projection, None, &environment, None)
        .await
        .unwrap();
    let current = state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = current.as_ref().unwrap();
    assert_eq!(manager.system, Some(KeyManagementSystem::HashicorpVault));
    assert_eq!(manager.client.class_name(), "HashicorpSecretManager");
    let missing = project(
        "general_settings:\n  key_management_system: os.environ/ABSENT\n",
        &environment,
    );
    let mut absent = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    absent
        .initialize(&missing, None, &environment, None)
        .await
        .unwrap();
    let absent_current = absent
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(absent_current.is_none());
}

#[tokio::test]
async fn literal_system_errors_are_reported() {
    let unsupported = project(
        "general_settings:\n  key_management_system: bogus\n",
        &env(&[]),
    );
    let mut unsupported_state =
        RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let error = unsupported_state
        .initialize(&unsupported, None, &env(&[]), None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RawSecretManagerError::Selection {
            source: ConfigBootError::InvalidKeyManagementSystem
        }
    ));
    let empty = project(
        "general_settings:\n  key_management_system: ''\n",
        &env(&[]),
    );
    let mut empty_state =
        RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let rejected = empty_state
        .initialize(&empty, None, &env(&[]), None)
        .await
        .unwrap_err();
    assert!(matches!(
        rejected,
        RawSecretManagerError::Selection {
            source: ConfigBootError::InvalidKeyManagementSystem
        }
    ));
    let empty_current = empty_state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(empty_current.is_none());
}

#[tokio::test]
async fn existing_client_skips_new_settings() {
    let client: Arc<dyn ManagerSecretReader> = Arc::new(RecordingReader {
        reads: Arc::new(Mutex::new(Vec::new())),
        value: "sk-manager",
    });
    let mut state = RawSecretManager::new(
        secret_lookup(Some(recording_manager(client))),
        Arc::new(PythonHooks::new(None)),
    );
    let projection = project(
        "general_settings:\n  key_management_system: aws_secret_manager\n  key_management_settings:\n    access_mode: bogus\n",
        &env(&[]),
    );
    state
        .initialize(
            &projection,
            None,
            &env(&[("AWS_REGION_NAME", "us-east-1")]),
            None,
        )
        .await
        .unwrap();
    let current = state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = current.as_ref().unwrap();
    assert_eq!(manager.system, Some(KeyManagementSystem::HashicorpVault));
    assert_eq!(manager.client.class_name(), "HashicorpSecretManager");
    assert!(state.settings.is_none());
}

#[tokio::test]
async fn raw_config_unchanged() {
    let config = config_from_yaml(
        "general_settings:\n  key_management_system: hashicorp_vault\n  key_management_settings:\n    kms_key_id: os.environ/KMS_ID\n    tags:\n      Environment: os.environ/TAG\nmodel_list:\n- model_name: gpt\n  litellm_params:\n    model: openai/gpt-4o-mini\n    api_key: os.environ/MODEL_KEY\n",
    );
    let original = config.clone();
    let projection = project_map(&config);
    let environment = env(&[
        ("HCP_VAULT_TOKEN", "token"),
        ("KMS_ID", "kms-id"),
        ("TAG", "Prod"),
    ]);
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    state
        .initialize(&projection, None, &environment, None)
        .await
        .unwrap();
    assert_eq!(config, original);
    let settings = state.settings.as_ref().unwrap();
    assert_eq!(settings.kms_key_id.as_deref(), Some("kms-id"));
    assert_eq!(
        settings
            .tags
            .as_ref()
            .unwrap()
            .get("Environment")
            .map(String::as_str),
        Some("Prod")
    );
    let raw_settings = projection.key_management_settings.as_ref().unwrap();
    assert_eq!(raw_settings["kms_key_id"], "os.environ/KMS_ID");
    assert_eq!(raw_settings["tags"]["Environment"], "os.environ/TAG");
}

#[tokio::test]
async fn settings_before_selection() {
    let environment = env(&[("AWS_REGION_NAME", "us-east-1")]);
    let projection = project(
        "general_settings:\n  key_management_system: aws_secret_manager\n  key_management_settings:\n    primary_secret_name: primary\n    access_mode: read_and_write\n",
        &environment,
    );
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    state
        .initialize(&projection, None, &environment, None)
        .await
        .unwrap();
    let current = state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = current.as_ref().unwrap();
    assert_eq!(manager.system, Some(KeyManagementSystem::AwsSecretManager));
    assert_eq!(manager.access_mode, SecretAccessMode::ReadAndWrite);
    assert_eq!(
        manager
            .settings
            .as_ref()
            .unwrap()
            .primary_secret_name
            .as_deref(),
        Some("primary")
    );
}

#[tokio::test]
async fn selection_error_keeps_settings() {
    let projection = project(
        "general_settings:\n  key_management_system: custom\n  key_management_settings:\n    custom_secret_manager: package.Manager\n    access_mode: write_only\n",
        &env(&[]),
    );
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let error = state
        .initialize(&projection, None, &env(&[]), None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RawSecretManagerError::Selection {
            source: ConfigBootError::CustomManagerConfigPath
        }
    ));
    let current = state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(current.is_none());
    let settings = state.settings.as_ref().unwrap();
    assert_eq!(settings.access_mode, SecretAccessMode::WriteOnly);
    assert_eq!(
        settings.custom_secret_manager.as_deref(),
        Some("package.Manager")
    );
}

#[tokio::test]
async fn settings_without_a_mapping_are_retained() {
    let environment = env(&[("AWS_REGION_NAME", "us-east-1")]);
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    initialize_with(
        &mut state,
        "general_settings:\n  key_management_system: aws_secret_manager\n  key_management_settings:\n    primary_secret_name: primary\n",
        &environment,
    ).await;
    assert_eq!(primary_secret_name(&state), Some("primary"));
    initialize_with(
        &mut state,
        "general_settings:\n  key_management_system: aws_secret_manager\n",
        &environment,
    )
    .await;
    assert_eq!(primary_secret_name(&state), Some("primary"));
    initialize_with(
        &mut state,
        "general_settings:\n  key_management_system: aws_secret_manager\n  key_management_settings: bogus\n",
        &environment,
    ).await;
    assert_eq!(primary_secret_name(&state), Some("primary"));
    let current = state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        current.as_ref().unwrap().system,
        Some(KeyManagementSystem::AwsSecretManager)
    );
}

#[tokio::test]
async fn missing_azure_uri_can_retry() {
    let (logs, _guard) = capture_logs();
    let projection = project(
        "general_settings:\n  key_management_system: azure_key_vault\n",
        &env(&[]),
    );
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    state
        .initialize(&projection, None, &env(&[]), None)
        .await
        .unwrap();
    let current = snapshot(&state);
    let missing = current.as_ref().unwrap();
    assert!(missing.system.is_none());
    assert_eq!(missing.client.class_name(), "NoneType");
    assert_eq!(
        logs.contents()
            .matches("AZURE_KEY_VAULT_URI is not set")
            .count(),
        1
    );
    let environment = env(&[("AZURE_KEY_VAULT_URI", "https://vault.azure.net")]);
    state
        .initialize(&projection, None, &environment, None)
        .await
        .unwrap();
    let retried = snapshot(&state);
    let manager = retried.as_ref().unwrap();
    assert_eq!(manager.system, Some(KeyManagementSystem::AzureKeyVault));
    assert!(manager.settings.is_some());
    assert_eq!(
        logs.contents()
            .matches("AZURE_KEY_VAULT_URI is not set")
            .count(),
        1
    );
}

#[tokio::test]
async fn manager_only_credential_resolves_on_first_load() {
    let source = "model_list:\n- model_name: gpt\n  litellm_params:\n    model: openai/gpt-4o-mini\n    api_key: os.environ/MODEL_KEY\ngeneral_settings:\n  key_management_system: hashicorp_vault\n";
    let environment = env(&[("HCP_VAULT_TOKEN", "token")]);
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    initialize_with(&mut state, source, &environment).await;
    let current = state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        current.as_ref().unwrap().system,
        Some(KeyManagementSystem::HashicorpVault)
    );
    let (api_key, reads) = staged_load_with(&state, source, &environment, "sk-manager");
    assert_eq!(api_key.as_deref(), Some("sk-manager"));
    // azure_url_policy and bedrock_services_search resolve it too, so count names, not reads
    assert!(!reads.is_empty());
    assert!(reads.iter().all(|name| name.as_str() == "MODEL_KEY"));
    initialize_with(
        &mut state,
        "general_settings:\n  key_management_system: aws_secret_manager\n",
        &environment,
    )
    .await;
    let still_installed = state
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        still_installed.as_ref().unwrap().system,
        Some(KeyManagementSystem::HashicorpVault)
    );
}

#[tokio::test]
async fn initialize_reaches_a_lookup_cloned_before_it() {
    let environment = env(&[("HCP_VAULT_TOKEN", "token")]);
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let lookup_clone = state.lookup.clone();
    initialize_with(
        &mut state,
        "general_settings:\n  key_management_system: hashicorp_vault\n",
        &environment,
    )
    .await;
    let current = lookup_clone
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = current.as_ref().unwrap();
    assert_eq!(manager.system, Some(KeyManagementSystem::HashicorpVault));
    assert_eq!(manager.client.class_name(), "HashicorpSecretManager");
}

#[tokio::test]
async fn initialize_keeps_a_manager_another_holder_installed() {
    let environment = env(&[("AWS_REGION_NAME", "us-east-1")]);
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let holder = state.lookup.clone();
    let client: Arc<dyn ManagerSecretReader> = Arc::new(RecordingReader {
        reads: Arc::new(Mutex::new(Vec::new())),
        value: "sk-manager",
    });
    *holder
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(recording_manager(client)));
    initialize_with(
        &mut state,
        "general_settings:\n  key_management_system: aws_secret_manager\n  key_management_settings:\n    primary_secret_name: primary\n",
        &environment,
    ).await;
    assert!(state.settings.is_none());
    let current = holder
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = current.as_ref().unwrap();
    assert_eq!(manager.system, Some(KeyManagementSystem::HashicorpVault));
    assert_eq!(manager.client.class_name(), "HashicorpSecretManager");
}

#[tokio::test]
async fn initialize_selects_after_another_holder_cleared_it() {
    let environment = env(&[("HCP_VAULT_TOKEN", "token")]);
    let source = "general_settings:\n  key_management_system: hashicorp_vault\n";
    let mut state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let holder = state.lookup.clone();
    initialize_with(&mut state, source, &environment).await;
    *holder
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = None;
    initialize_with(&mut state, source, &environment).await;
    let current = holder
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = current.as_ref().unwrap();
    assert_eq!(manager.system, Some(KeyManagementSystem::HashicorpVault));
    assert_eq!(manager.client.class_name(), "HashicorpSecretManager");
}

#[tokio::test]
async fn bootstrap_resolves_embedded_environment_prefixes_once() {
    let environment = env(&[("KMS", "aws_kms"), ("os.environ/KMS", "hashicorp_vault")]);
    let state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let resolved = state
        .resolve_system("os.environ/os.os.environ/environ/KMS", &environment, None)
        .await
        .unwrap();
    assert_eq!(resolved.as_deref(), Some("hashicorp_vault"));
}

#[tokio::test]
async fn environment_system_resolution_ignores_a_newer_manager() {
    let environment = env(&[("KMS", "hashicorp_vault")]);
    let state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let reads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let client: Arc<dyn ManagerSecretReader> = Arc::new(RecordingReader {
        reads: Arc::clone(&reads),
        value: "unrelated-manager-secret",
    });
    let mut manager = recording_manager(client);
    manager.hosted_keys = None;
    *state
        .lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager));
    let resolved = state
        .resolve_system("os.environ/KMS", &environment, None)
        .await
        .expect("the environment system resolves");
    assert_eq!(resolved.as_deref(), Some("hashicorp_vault"));
    let oidc = state
        .resolve_system("os.environ/oidc/env/KMS", &environment, None)
        .await
        .expect("the OIDC system resolves");
    assert_eq!(oidc.as_deref(), Some("hashicorp_vault"));
    assert!(
        reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test]
async fn environment_system_resolution_uses_the_initial_snapshot() {
    let environment = env(&[("KMS", "from-environment")]);
    let state = RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None)));
    let reads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let client: Arc<dyn ManagerSecretReader> = Arc::new(RecordingReader {
        reads: Arc::clone(&reads),
        value: "from-snapshot",
    });
    let mut manager = recording_manager(client);
    manager.hosted_keys = None;
    let resolved = state
        .resolve_system("os.environ/KMS", &environment, Some(&manager))
        .await
        .expect("the snapshot system resolves");
    assert_eq!(resolved.as_deref(), Some("from-snapshot"));
    let recorded = reads.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(recorded, vec!["KMS".to_owned()]);
}
