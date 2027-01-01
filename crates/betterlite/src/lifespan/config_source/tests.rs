#![cfg(test)]

use std::collections::BTreeMap;
use std::env::home_dir;
use std::error::Error as _;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::includes::LoadError;
use betterlite_config::tls::VerifySetting;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::custom_interface::CustomParams;
use betterlite_secret_managers::google_secret_manager::GoogleSecretManagerError;
use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_lookup::ports::{
    OidcHttp, OidcHttpError, OidcRequest, OidcResponse,
};
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_secret_managers::secret_read_dispatch::protocols::{
    GoogleSecretManagerClient, ManagerSecretReader,
};
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_server_management::python_hooks::PythonHooks;
use secrecy::{ExposeSecret as _, SecretString};

use crate::config_boot::test_support::{
    capture_logs, config_from_yaml, managed_state, secret_lookup,
};
use crate::lifespan::config_load::error::ConfigLoadError;
use crate::lifespan::error::LifespanError;
use crate::proxy_cli::deps::{CliIo, CliParts};
use crate::proxy_cli::run_cli;

struct MapReader {
    values: BTreeMap<String, String>,
    reads: Mutex<Vec<String>>,
}

impl MapReader {
    fn reads(&self) -> Vec<String> {
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ManagerSecretReader for MapReader {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            self.reads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(secret_name.to_owned());
            self.values
                .get(secret_name)
                .map(|value| SecretString::from(value.as_str()))
        })
    }
}

fn reader(values: &[(&str, &str)]) -> Arc<MapReader> {
    Arc::new(MapReader {
        values: values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        reads: Mutex::new(Vec::new()),
    })
}

fn lookup_with(
    client: SecretManagerClient,
    system: KeyManagementSystem,
    access_mode: SecretAccessMode,
    hosted_keys: Option<Vec<String>>,
) -> SecretLookup {
    secret_lookup(Some(ManagerState {
        client,
        settings: Some(SecretManagerSettings {
            primary_secret_name: None,
            optional_params: CustomParams::new(),
        }),
        system: Some(system),
        access_mode,
        hosted_keys,
        writer: None,
    }))
}

fn lookup_for(
    reader: &Arc<MapReader>,
    access_mode: SecretAccessMode,
    hosted_keys: Option<Vec<String>>,
) -> SecretLookup {
    let client: Arc<dyn ManagerSecretReader> = Arc::<MapReader>::clone(reader);
    lookup_with(
        SecretManagerClient::Vault(client),
        KeyManagementSystem::HashicorpVault,
        access_mode,
        hosted_keys,
    )
}

struct MissingGoogleSecret;

impl GoogleSecretManagerClient for MissingGoogleSecret {
    fn get_secret_from_google_secret_manager<'borrowed>(
        &'borrowed self,
        _secret_name: &'borrowed str,
    ) -> SecretFuture<'borrowed, Option<SecretString>, GoogleSecretManagerError> {
        Box::pin(async move { Ok(None) })
    }
}

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn write_yaml(directory: &tempfile::TempDir, name: &str, source: &str) -> String {
    let path = directory.path().join(name);
    fs::write(&path, source).unwrap();
    path.to_str().unwrap().to_owned()
}

async fn load_source(
    source: &str,
    environment: &BTreeMap<String, String>,
    lookup: &SecretLookup,
) -> Result<Config, LifespanError> {
    let directory = tempfile::tempdir().unwrap();
    let path = write_yaml(&directory, "config.yaml", source);
    let python_hooks = Arc::new(PythonHooks::new(None));
    super::load(&path, environment, lookup, &python_hooks).await
}

fn missing_environment(error: &LifespanError, variable: &str) -> bool {
    matches!(
        error,
        LifespanError::ConfigFile { source, .. }
            if matches!(
                source.as_ref(),
                LoadError::Config {
                    source: ConfigError::MissingEnvironment { variable: missing, .. }
                } if missing.as_str() == variable
            )
    )
}

fn model_key_source() -> &'static str {
    "model_list:\n  - model_name: managed\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: os.environ/OPENAI_KEY\n    model_info:\n      id: managed-id\n      access_groups: [default]\ngeneral_settings:\n  master_key: sk-test\n"
}

fn master_key(config: &Config) -> Option<String> {
    config
        .general_settings
        .master_key
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned())
}

fn model_api_key(config: &Config) -> Option<String> {
    config.model_list[0]
        .litellm_params
        .api_key
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned())
}

#[tokio::test]
async fn manager_reference_model_api_key_held_only_by_manager_loads() {
    let fake = reader(&[("OPENAI_KEY", "sk-vault-held")]);
    let lookup = lookup_for(&fake, SecretAccessMode::ReadOnly, None);
    let source = "model_list:\n  - model_name: managed\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: os.environ/OPENAI_KEY\n      timeout: 15\n      ssl_verify: false\n      api_version: null\n    model_info:\n      id: managed-id\n      access_groups: [default]\ngeneral_settings:\n  master_key: sk-test\n";
    let env = environment(&[]);
    let config = load_source(source, &env, &lookup).await.unwrap();
    assert_eq!(model_api_key(&config).as_deref(), Some("sk-vault-held"));
    assert_eq!(fake.reads(), vec!["OPENAI_KEY".to_owned()]);
    let ConfigValue::List(models) = &config.document.values["model_list"] else {
        panic!("model_list is a list");
    };
    let ConfigValue::Object(entry) = &models[0] else {
        panic!("a model entry is a mapping");
    };
    let ConfigValue::Object(params) = &entry["litellm_params"] else {
        panic!("litellm_params is a mapping");
    };
    assert_eq!(
        params["api_key"],
        ConfigValue::Text("sk-vault-held".to_owned())
    );
    assert_eq!(params["ssl_verify"], ConfigValue::Bool(false));
    let ConfigValue::Number(timeout) = &params["timeout"] else {
        panic!("timeout is a number");
    };
    assert_eq!(timeout.as_i64(), Some(15));
    assert_eq!(params["api_version"], ConfigValue::Null);
    let ConfigValue::Object(info) = &entry["model_info"] else {
        panic!("model_info is a mapping");
    };
    assert_eq!(info["id"], ConfigValue::Text("managed-id".to_owned()));
    assert_eq!(
        info["access_groups"],
        ConfigValue::List(vec![ConfigValue::Text("default".to_owned())])
    );
}

#[tokio::test]
async fn manager_reference_missing_from_fake_fails_even_when_environment_holds_it() {
    let fake = reader(&[]);
    let lookup = lookup_for(&fake, SecretAccessMode::ReadOnly, None);
    let env = environment(&[("OPENAI_KEY", "sk-from-env")]);
    let (logs, _guard) = capture_logs();
    let source = "model_list:\n  - model_name: managed\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: os.environ/OPENAI_KEY\ngeneral_settings:\n  master_key: sk-test\n";
    let error = load_source(source, &env, &lookup)
        .await
        .expect_err("the loader refuses the missing reference");
    assert!(missing_environment(&error, "OPENAI_KEY"), "{error}");
    let contents = logs.contents();
    assert!(
        contents.contains("os.environ/OPENAI_KEY is absent from the configured secret manager"),
        "{contents}"
    );
    assert!(contents.contains("missing_environment"), "{contents}");
    assert_eq!(
        env.get("OPENAI_KEY").map(String::as_str),
        Some("sk-from-env")
    );
    assert_eq!(fake.reads(), vec!["OPENAI_KEY".to_owned()]);
}

#[tokio::test]
async fn manager_reference_cyberark_missing_fails_even_when_environment_holds_it() {
    let fake = reader(&[]);
    let client: Arc<dyn ManagerSecretReader> = Arc::<MapReader>::clone(&fake);
    let lookup = lookup_with(
        SecretManagerClient::CyberArk(client),
        KeyManagementSystem::Cyberark,
        SecretAccessMode::ReadOnly,
        None,
    );
    let env = environment(&[("OPENAI_KEY", "sk-from-env")]);
    let error = load_source(model_key_source(), &env, &lookup)
        .await
        .expect_err("the loader refuses the missing reference");
    assert!(missing_environment(&error, "OPENAI_KEY"), "{error}");
    assert_eq!(fake.reads(), vec!["OPENAI_KEY".to_owned()]);
}

#[tokio::test]
async fn manager_reference_google_secret_manager_missing_falls_back_to_environment() {
    let lookup = lookup_with(
        SecretManagerClient::GoogleSecretManager(Arc::new(MissingGoogleSecret)),
        KeyManagementSystem::GoogleSecretManager,
        SecretAccessMode::ReadOnly,
        None,
    );
    let env = environment(&[("OPENAI_KEY", "sk-from-env")]);
    let config = load_source(model_key_source(), &env, &lookup)
        .await
        .unwrap();
    assert_eq!(model_api_key(&config).as_deref(), Some("sk-from-env"));
}

#[tokio::test]
async fn manager_reference_name_outside_hosted_keys_reads_environment_only() {
    let fake = reader(&[]);
    let lookup = lookup_for(
        &fake,
        SecretAccessMode::ReadOnly,
        Some(vec!["HOSTED_KEY".to_owned()]),
    );
    let env = environment(&[("OPENAI_KEY", "sk-from-env")]);
    let (logs, _guard) = capture_logs();
    let config = load_source(model_key_source(), &env, &lookup)
        .await
        .unwrap();
    assert_eq!(model_api_key(&config).as_deref(), Some("sk-from-env"));
    assert!(fake.reads().is_empty());
    let absent = environment(&[]);
    let error = load_source(model_key_source(), &absent, &lookup)
        .await
        .expect_err("the loader refuses the unset reference");
    assert!(missing_environment(&error, "OPENAI_KEY"), "{error}");
    assert!(fake.reads().is_empty());
    assert!(
        !logs
            .contents()
            .contains("is absent from the configured secret manager")
    );
}

#[tokio::test]
async fn manager_reference_write_only_access_mode_reads_environment() {
    let fake = reader(&[("OPENAI_KEY", "sk-managed")]);
    let lookup = lookup_for(&fake, SecretAccessMode::WriteOnly, None);
    let env = environment(&[("OPENAI_KEY", "sk-from-env")]);
    let config = load_source(model_key_source(), &env, &lookup)
        .await
        .unwrap();
    assert_eq!(model_api_key(&config).as_deref(), Some("sk-from-env"));
    assert!(fake.reads().is_empty());
    let absent = environment(&[]);
    let error = load_source(model_key_source(), &absent, &lookup)
        .await
        .expect_err("the loader refuses the unset reference");
    assert!(missing_environment(&error, "OPENAI_KEY"), "{error}");
    assert!(fake.reads().is_empty());
}

#[tokio::test]
async fn manager_reference_oidc_environment_master_key_loads() {
    let lookup = secret_lookup(Some(managed_state(None)));
    let env = environment(&[("OIDC_TOKEN", "token-from-variable")]);
    let source = "general_settings:\n  master_key: os.environ/oidc/env/OIDC_TOKEN\n";
    let config = load_source(source, &env, &lookup).await.unwrap();
    assert_eq!(master_key(&config).as_deref(), Some("token-from-variable"));
    assert_eq!(
        env.get("OIDC_TOKEN").map(String::as_str),
        Some("token-from-variable")
    );
    assert!(!env.contains_key("oidc/env/OIDC_TOKEN"));
}

#[tokio::test]
async fn manager_reference_string_directly_in_list_is_not_read_through_lookup() {
    let fake = reader(&[("FIELDS", "manager-value")]);
    let lookup = lookup_for(&fake, SecretAccessMode::ReadOnly, None);
    let env = environment(&[]);
    let source = "litellm_settings:\n  bedrock_request_metadata_fields: [user_api_key_hash, os.environ/FIELDS]\n";
    let config = load_source(source, &env, &lookup).await.unwrap();
    assert_eq!(
        config.litellm_settings.bedrock_metadata_fields,
        vec![
            "user_api_key_hash".to_owned(),
            "os.environ/FIELDS".to_owned()
        ]
    );
    assert!(fake.reads().is_empty());
}

#[tokio::test]
async fn manager_reference_environment_keeps_no_manager_value() {
    let fake = reader(&[("OPENAI_KEY", "sk-managed")]);
    let lookup = lookup_for(&fake, SecretAccessMode::ReadOnly, None);
    let env = environment(&[("PLAIN", "kept")]);
    let before = env.clone();
    let config = load_source(model_key_source(), &env, &lookup)
        .await
        .unwrap();
    assert_eq!(model_api_key(&config).as_deref(), Some("sk-managed"));
    assert_eq!(env, before);
    assert!(!env.values().any(|value| value == "sk-managed"));
}

#[tokio::test]
async fn manager_reference_manager_value_wins_over_environment() {
    let fake = reader(&[("OPENAI_KEY", "sk-managed")]);
    let lookup = lookup_for(&fake, SecretAccessMode::ReadOnly, None);
    let env = environment(&[("OPENAI_KEY", "sk-from-env")]);
    let config = load_source(model_key_source(), &env, &lookup)
        .await
        .unwrap();
    assert_eq!(model_api_key(&config).as_deref(), Some("sk-managed"));
}

#[tokio::test]
async fn manager_reference_plain_environment_value_loads_without_manager() {
    let lookup = secret_lookup(None);
    let env = environment(&[("OPENAI_KEY", "sk-plain")]);
    let config = load_source(model_key_source(), &env, &lookup)
        .await
        .unwrap();
    assert_eq!(model_api_key(&config).as_deref(), Some("sk-plain"));
}

#[tokio::test]
async fn manager_reference_missing_plain_environment_value_has_no_absent_warning() {
    let lookup = secret_lookup(None);
    let env = environment(&[]);
    let (logs, _guard) = capture_logs();
    let error = load_source(model_key_source(), &env, &lookup)
        .await
        .expect_err("the loader refuses the unset reference");
    assert!(missing_environment(&error, "OPENAI_KEY"), "{error}");
    let contents = logs.contents();
    assert!(contents.contains("missing_environment"), "{contents}");
    assert!(!contents.contains("is absent from the configured secret manager"));
}

#[tokio::test]
async fn manager_reference_boolean_answer_is_rendered_lowercase() {
    let fake = reader(&[("TRUE_FLAG", "True"), ("FALSE_FLAG", "False")]);
    let lookup = lookup_for(&fake, SecretAccessMode::ReadOnly, None);
    let env = environment(&[]);
    let source = "environment_variables:\n  FLAG_TRUE: os.environ/TRUE_FLAG\n  FLAG_FALSE: os.environ/FALSE_FLAG\n";
    let config = load_source(source, &env, &lookup).await.unwrap();
    assert_eq!(
        config
            .environment_variables
            .get("FLAG_TRUE")
            .and_then(Option::as_ref)
            .map(|secret| secret.expose_secret().to_owned())
            .as_deref(),
        Some("true")
    );
    assert_eq!(
        config
            .environment_variables
            .get("FLAG_FALSE")
            .and_then(Option::as_ref)
            .map(|secret| secret.expose_secret().to_owned())
            .as_deref(),
        Some("false")
    );
}

#[tokio::test]
async fn manager_reference_included_file_reference_resolves_through_manager() {
    let directory = tempfile::tempdir().unwrap();
    let main = write_yaml(
        &directory,
        "main.yaml",
        "include: [included.yaml]\ngeneral_settings:\n  master_key: sk-test\n",
    );
    write_yaml(
        &directory,
        "included.yaml",
        "model_list:\n  - model_name: included\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: os.environ/INCLUDED_KEY\n",
    );
    let fake = reader(&[("INCLUDED_KEY", "sk-included")]);
    let lookup = lookup_for(&fake, SecretAccessMode::ReadOnly, None);
    let env = environment(&[]);
    let hooks = Arc::new(PythonHooks::new(None));
    let config = super::load(&main, &env, &lookup, &hooks).await.unwrap();
    assert_eq!(model_api_key(&config).as_deref(), Some("sk-included"));
    assert_eq!(fake.reads(), vec!["INCLUDED_KEY".to_owned()]);
}

#[tokio::test]
async fn manager_reference_projection_initializes_the_selected_manager() {
    let lookup = secret_lookup(None);
    let env = environment(&[("HCP_VAULT_TOKEN", "vault-token")]);
    let source = "general_settings:\n  master_key: sk-test\n  key_management_system: hashicorp_vault\n  key_management_settings:\n    access_mode: write_only\n    hosted_keys: [HELD_KEY]\nlitellm_settings:\n  ssl_verify: false\n";
    let config = load_source(source, &env, &lookup).await.unwrap();
    assert_eq!(master_key(&config).as_deref(), Some("sk-test"));
    let installed = lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(state) = installed.as_deref() else {
        panic!("the load installed the manager");
    };
    assert_eq!(state.system, Some(KeyManagementSystem::HashicorpVault));
    assert_eq!(state.access_mode, SecretAccessMode::WriteOnly);
    assert_eq!(state.hosted_keys, Some(vec!["HELD_KEY".to_owned()]));
    assert!(matches!(state.client, SecretManagerClient::Vault(_)));
}

#[tokio::test]
async fn manager_reference_invalid_key_management_system_fails_before_typed_load() {
    let lookup = secret_lookup(None);
    let env = environment(&[]);
    let text = "general_settings:\n  master_key: sk-test\n  key_management_system: not_a_system\n";
    let error = load_source(text, &env, &lookup)
        .await
        .expect_err("the load refuses the unknown manager");
    let LifespanError::ConfigLoad(ConfigLoadError::SecretsManager(failure)) = &error else {
        panic!("the load reports the secret manager error: {error}");
    };
    assert_eq!(failure.to_string(), "could not select the secret manager");
    assert_eq!(
        failure
            .as_ref()
            .source()
            .map(ToString::to_string)
            .as_deref(),
        Some("Invalid Key Management System selected")
    );
}

struct FixedOidc;

impl OidcHttp for FixedOidc {
    fn get(&self, _request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        Box::pin(async move {
            Ok(OidcResponse {
                status: 200,
                body: b"google-token".to_vec(),
            })
        })
    }
}

#[tokio::test]
async fn manager_reference_google_oidc_token_cache_survives_the_load() {
    let mut lookup = secret_lookup(None);
    lookup.oidc_http = Arc::new(FixedOidc);
    let env = environment(&[]);
    let source = "general_settings:\n  master_key: os.environ/oidc/google/audience\n";
    let config = load_source(source, &env, &lookup).await.unwrap();
    assert_eq!(master_key(&config).as_deref(), Some("google-token"));
    let cache = lookup
        .oidc_cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        cache
            .get("oidc/google/audience")
            .map(|(token, _)| token.expose_secret().to_owned())
            .as_deref(),
        Some("google-token")
    );
}

#[test]
fn manager_reference_litellm_ssl_verify_reads_the_setting() {
    let disabled = config_from_yaml("litellm_settings:\n  ssl_verify: false\n");
    assert_eq!(
        super::manager::litellm_ssl_verify(&disabled),
        Some(VerifySetting::Bool(false))
    );
    let absent = config_from_yaml("model_list: []\n");
    assert_eq!(super::manager::litellm_ssl_verify(&absent), None);
}

#[tokio::test]
async fn manager_reference_vertex_adc_keeps_the_system_home_fallback() {
    let lookup = secret_lookup(None);
    let env = environment(&[]);
    let source = "litellm_settings:\n  vertex_project: test-project\n";
    let config = load_source(source, &env, &lookup).await.unwrap();
    let expected = home_dir().map(|home| {
        home.join(".config")
            .join("gcloud")
            .join("application_default_credentials.json")
    });
    assert_eq!(
        config
            .sections
            .vertex_credential_sources
            .adc
            .gcloud_credentials,
        expected
    );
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
        if secret_name == "ORACLE_CUSTOM_KEY":
            return "sk-custom-held"
        return None
"#;

fn write_custom_manager(directory: &tempfile::TempDir) {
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
    fs::write(
        directory.path().join("custom_manager.py"),
        CUSTOM_MANAGER_MODULE,
    )
    .unwrap();
}

#[tokio::test]
async fn python_custom_reference_loads() {
    let directory = tempfile::tempdir().unwrap();
    write_custom_manager(&directory);
    let source = "model_list:\n  - model_name: custom\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: os.environ/ORACLE_CUSTOM_KEY\ngeneral_settings:\n  key_management_system: custom\n  key_management_settings:\n    custom_secret_manager: custom_manager.Manager\n";
    let path = write_yaml(&directory, "config.yaml", source);
    let env = environment(&[]);
    let lookup = secret_lookup(None);
    let hooks = Arc::new(PythonHooks::new(Some(PathBuf::from(path.as_str()))));
    let config = super::load(&path, &env, &lookup, &hooks).await.unwrap();
    assert_eq!(model_api_key(&config).as_deref(), Some("sk-custom-held"));
    assert!(!env.contains_key("ORACLE_CUSTOM_KEY"));
    assert!(!env.values().any(|value| value == "sk-custom-held"));
    hooks.shutdown().await;
}

#[tokio::test]
async fn database_writer_url_resolves_through_the_lookup() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_yaml(
        &directory,
        "database.yaml",
        "model_list: []\ngeneral_settings:\n  master_key: sk-test\n  database_url: os.environ/DB_REF\n",
    );
    let mut env = environment(&[("DB_REF", "sqlite:///tmp/not-postgres.db")]);
    let (io, _output, _stderr) = CliIo::buffered();
    let args = vec![
        "--config".to_owned(),
        path,
        "--skip_server_startup".to_owned(),
    ];
    let code = run_cli(&args, &mut env, &io, &CliParts::default()).await;
    assert_ne!(code, ExitCode::SUCCESS);
    assert_eq!(
        env.get("DATABASE_URL").map(String::as_str),
        Some("sqlite:///tmp/not-postgres.db")
    );
}
