use std::collections::BTreeMap;
use std::iter::once;
use std::panic;
use std::path::Path;
use std::sync::{Arc, PoisonError};
use std::thread::Builder;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::secret_manager_bootstrap::{
    Raw as BootstrapRaw, RawGeneral as BootstrapRawGeneral, Settings as BootstrapSettings,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::VerifySetting;
use betterlite_secret_managers::secret_helpers::{
    SecretManagerReadState, manager_read_is_consulted,
};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_lookup::ports::OidcTokenCache;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::python_hooks::PythonHooks;
use secrecy::ExposeSecret as _;
use tokio::sync::oneshot;
use tracing::Span;
use tracing::dispatcher::{get_default, set_default};

use crate::config_boot::raw_secret_manager::{RawSecretManager, RawSecretManagerError};
use crate::db_config_overlay::environ::{
    ENVIRONMENT_PREFIX, ReferenceVisit, collect_references, restore_oidc_tokens, walk_entries,
};
use crate::lifespan::config_load::error::ConfigLoadError;

const GENERAL_SETTINGS: &str = "general_settings";
const KEY_MANAGEMENT_SYSTEM: &str = "key_management_system";
const KEY_MANAGEMENT_SETTINGS: &str = "key_management_settings";
const LITELLM_SETTINGS: &str = "litellm_settings";
const SSL_VERIFY: &str = "ssl_verify";
const MODEL_LIST: &str = "model_list";
const OIDC_PREFIX: &str = "oidc/";

pub(super) struct PreparedLoad {
    pub(super) config: ConfigMap,
    pub(super) environment: BTreeMap<String, String>,
}

// The manager transport blocks, so the whole raw-config initialization and walk runs off the async runtime.
pub(super) async fn prepare(
    config: ConfigMap,
    config_path: &Path,
    environment: &BTreeMap<String, String>,
    secrets: &SecretLookup,
    python_hooks: &Arc<PythonHooks>,
) -> Result<PreparedLoad, ConfigLoadError> {
    let path = config_path.to_path_buf();
    let process = environment.clone();
    let lookup = SecretLookup::clone(secrets);
    let hooks = Arc::clone(python_hooks);
    let dispatch = get_default(Clone::clone);
    let span = Span::current();
    let (sender, receiver) = oneshot::channel();
    let worker = Builder::new()
        .name("config-load-secrets".to_owned())
        .spawn(move || {
            let (outcome, cache) = {
                let _dispatch = set_default(&dispatch);
                span.in_scope(|| resolve_references(config, &path, &process, lookup, hooks))
            };
            let _sent = sender.send((outcome, cache));
        })
        .map_err(|source| ConfigLoadError::EnvironmentThread { source })?;
    let answer = receiver.await;
    match worker.join() {
        Ok(()) => {}
        Err(payload) => panic::resume_unwind(payload),
    }
    let (outcome, cache) = answer.map_err(|_canceled| ConfigLoadError::EnvironmentCanceled)?;
    restore_oidc_tokens(secrets, cache);
    outcome
}

fn resolve_references(
    config: ConfigMap,
    path: &Path,
    environment: &BTreeMap<String, String>,
    lookup: SecretLookup,
    python_hooks: Arc<PythonHooks>,
) -> (Result<PreparedLoad, ConfigLoadError>, OidcTokenCache) {
    let mut manager = RawSecretManager {
        lookup,
        settings: None,
        python_hooks,
    };
    let outcome = initialize_and_resolve(&mut manager, config, path, environment);
    let RawSecretManager { lookup: loaded, .. } = manager;
    (outcome, loaded.oidc_cache)
}

fn initialize_and_resolve(
    manager: &mut RawSecretManager,
    mut config: ConfigMap,
    path: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<PreparedLoad, ConfigLoadError> {
    initialize_manager(manager, &config, path, environment)?;
    let names = collect_references(&mut config);
    let mut loader_environment = environment.clone();
    let mut answers = BTreeMap::new();
    let installed = snapshot_manager(manager);
    let hides_fallback = installed.as_deref().is_some_and(hides_missing_environment);
    for name in names {
        let reference = format!("{ENVIRONMENT_PREFIX}{name}");
        let consulted = installed.as_deref().is_some_and(|state| {
            manager_read_is_consulted(
                SecretManagerReadState {
                    client_exists: !matches!(&state.client, SecretManagerClient::Uninitialized),
                    settings_exist: state.settings.is_some(),
                    access_mode: state.access_mode,
                    hosted_keys: state.hosted_keys.as_deref(),
                },
                &reference,
            )
        });
        let hide_environment = consulted && hides_fallback && !name.starts_with(OIDC_PREFIX);
        let lookup_answer = read_answer(manager, environment, &reference, &name, hide_environment)?;
        if let Some(resolved) = lookup_answer {
            store_answer(&mut loader_environment, &mut answers, &name, resolved);
        } else {
            drop(loader_environment.remove(&name));
            if consulted {
                tracing::warn!("{reference} is absent from the configured secret manager");
            }
        }
    }
    Ok(prepared_load(config, &answers, loader_environment))
}

fn initialize_manager(
    manager: &mut RawSecretManager,
    config: &ConfigMap,
    path: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<(), ConfigLoadError> {
    let projection = bootstrap_projection(config, environment)?;
    let ssl_setting = litellm_ssl_verify(config);
    manager
        .initialize(&projection, Some(path), environment, ssl_setting.as_ref())
        .map_err(|source| ConfigLoadError::SecretsManager(Box::new(source)))?;
    Ok(())
}

fn snapshot_manager(manager: &RawSecretManager) -> Option<Arc<ManagerState>> {
    let snapshot = manager
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    snapshot.clone()
}

fn store_answer(
    environment: &mut BTreeMap<String, String>,
    answers: &mut BTreeMap<String, JsonValue>,
    name: &str,
    resolved: SecretValue,
) {
    match resolved {
        SecretValue::Text(secret) => {
            let text = secret.expose_secret().to_owned();
            let reference = format!("{ENVIRONMENT_PREFIX}{name}");
            drop(environment.insert(name.to_owned(), text.clone()));
            drop(answers.insert(reference, JsonValue::String(text)));
        }
        SecretValue::Bool(flag) => {
            let reference = format!("{ENVIRONMENT_PREFIX}{name}");
            drop(environment.insert(name.to_owned(), flag.to_string()));
            drop(answers.insert(reference, JsonValue::Bool(flag)));
        }
    }
}

fn prepared_load(
    mut config: ConfigMap,
    answers: &BTreeMap<String, JsonValue>,
    environment: BTreeMap<String, String>,
) -> PreparedLoad {
    apply_document_answers(&mut config, answers);
    PreparedLoad {
        config,
        environment,
    }
}

// Deviation (docs/deviations/B10441.yaml): LiteLLM's Vault and CyberArk dispatch raises on a missing secret and get_secret then reads os.environ; hiding the name keeps a missing manager-held reference fail-closed.
fn read_answer(
    manager: &RawSecretManager,
    environment: &BTreeMap<String, String>,
    reference: &str,
    name: &str,
    hide_environment: bool,
) -> Result<Option<SecretValue>, ConfigLoadError> {
    let hidden = hide_environment.then(|| {
        let mut copy = environment.clone();
        drop(copy.remove(name));
        copy
    });
    let lookup_environment = hidden.as_ref().unwrap_or(environment);
    manager
        .lookup
        .get_secret(lookup_environment, reference, None)
        .map_err(|source| ConfigLoadError::SecretLookup(Box::new(source)))
}

fn hides_missing_environment(installed: &ManagerState) -> bool {
    match &installed.client {
        SecretManagerClient::Vault(_) => {
            installed.system == Some(KeyManagementSystem::HashicorpVault)
        }
        SecretManagerClient::CyberArk(_) => installed.system == Some(KeyManagementSystem::Cyberark),
        SecretManagerClient::AzureKeyVault(_)
        | SecretManagerClient::GoogleKms(_)
        | SecretManagerClient::AwsKms(_)
        | SecretManagerClient::AwsSecretManager(_)
        | SecretManagerClient::GoogleSecretManager(_)
        | SecretManagerClient::Custom(_)
        | SecretManagerClient::Infisical(_)
        | SecretManagerClient::Uninitialized => false,
    }
}

fn bootstrap_projection(
    config: &ConfigMap,
    environment: &BTreeMap<String, String>,
) -> Result<BootstrapSettings, ConfigLoadError> {
    let Some(general) = config.get(GENERAL_SETTINGS).and_then(JsonValue::as_object) else {
        return Ok(BootstrapSettings::default());
    };
    let raw = BootstrapRaw {
        general_settings: BootstrapRawGeneral {
            key_management_system: general.get(KEY_MANAGEMENT_SYSTEM).cloned(),
            key_management_settings: general.get(KEY_MANAGEMENT_SETTINGS).cloned(),
        },
    };
    raw.convert(environment).map_err(|source| {
        ConfigLoadError::SecretsManager(Box::new(RawSecretManagerError::Settings { source }))
    })
}

pub(super) fn litellm_ssl_verify(config: &ConfigMap) -> Option<VerifySetting> {
    let settings = config.get(LITELLM_SETTINGS)?.as_object()?;
    let value = settings.get(SSL_VERIFY)?;
    serde_json::from_value(value.clone()).ok()
}

// The router reads model_list from the loaded document, so the references become their answers there as LiteLLM writes them into its config dict.
fn apply_document_answers(config: &mut ConfigMap, answers: &BTreeMap<String, JsonValue>) {
    if let Some(flag) = config
        .get_mut(GENERAL_SETTINGS)
        .and_then(|fields| fields.get_mut("use_x_forwarded_for"))
        && let Some(reference) = flag
            .as_str()
            .filter(|raw| raw.starts_with(ENVIRONMENT_PREFIX))
    {
        *flag = answers.get(reference).cloned().unwrap_or(JsonValue::Null);
    }
    if answers.is_empty() {
        return;
    }
    let Some(model_list) = config.get_mut(MODEL_LIST) else {
        return;
    };
    let mut visit = ReferenceVisit::Substitute { answers };
    walk_entries(&mut visit, once(model_list), 0).unwrap_or_default();
}
