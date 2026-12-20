use std::collections::BTreeMap;
use std::convert::Infallible;
use std::iter::once;
use std::panic;
use std::path::Path;
use std::sync::PoisonError;
use std::thread::Builder;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::secret_manager_bootstrap::{
    Raw as BootstrapRaw, RawGeneral as BootstrapRawGeneral, Settings as BootstrapSettings,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::VerifySetting;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_helpers::{
    SecretManagerReadState, manager_read_is_consulted,
};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_lookup::ports::OidcTokenCache;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use secrecy::ExposeSecret as _;
use tokio::sync::oneshot;
use tracing::Span;
use tracing::dispatcher::{get_default, set_default};

use crate::config_boot::raw_secret_manager::{RawSecretManager, RawSecretManagerError};
use crate::db_config_overlay::environ::{
    ENVIRONMENT_PREFIX, ReferenceVisitor, collect_references, restore_oidc_tokens, walk_entries,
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
    pub(super) environment: BTreeMap<String, String>,
    pub(super) answers: BTreeMap<String, JsonValue>,
}

// The manager transport blocks, so the whole raw-config initialization and walk runs off the async runtime.
pub(super) async fn prepare(
    config: ConfigMap,
    config_path: &Path,
    environment: &BTreeMap<String, String>,
    secrets: &SecretLookup,
) -> Result<PreparedLoad, ConfigLoadError> {
    let path = config_path.to_path_buf();
    let process = environment.clone();
    let lookup = SecretLookup::clone(secrets);
    let dispatch = get_default(Clone::clone);
    let span = Span::current();
    let (sender, receiver) = oneshot::channel();
    let worker = Builder::new()
        .name("config-load-secrets".to_owned())
        .spawn(move || {
            let (outcome, cache) = {
                let _dispatch = set_default(&dispatch);
                span.in_scope(|| resolve_references(config, &path, &process, lookup))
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
) -> (Result<PreparedLoad, ConfigLoadError>, OidcTokenCache) {
    let mut manager = RawSecretManager::new(lookup);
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
    let projection = bootstrap_projection(&config, environment)?;
    let ssl_setting = litellm_ssl_verify(&config);
    manager
        .initialize(&projection, Some(path), environment, ssl_setting.as_ref())
        .map_err(|source| ConfigLoadError::SecretsManager(Box::new(source)))?;
    let names = collect_references(&mut config);
    let mut loader_environment = environment.clone();
    let mut answers = BTreeMap::new();
    for name in names {
        let reference = format!("{ENVIRONMENT_PREFIX}{name}");
        let answer = read_answer(manager, environment, &reference, &name)?;
        match answer {
            Some(SecretValue::Text(secret)) => {
                let text = secret.expose_secret().to_owned();
                drop(loader_environment.insert(name, text.clone()));
                drop(answers.insert(reference, JsonValue::String(text)));
            }
            Some(SecretValue::Bool(flag)) => {
                drop(loader_environment.insert(name, flag.to_string()));
                drop(answers.insert(reference, JsonValue::Bool(flag)));
            }
            None => {
                drop(loader_environment.remove(&name));
                drop(answers.insert(reference.clone(), JsonValue::Null));
                warn_absent(manager, &reference);
            }
        }
    }
    Ok(PreparedLoad {
        environment: loader_environment,
        answers,
    })
}

// LiteLLM's Vault and CyberArk readers swallow a missing secret into None, while the dispatch reports it as an error that falls back to os.environ; hiding the name keeps the load on the manager's answer.
fn read_answer(
    manager: &RawSecretManager,
    environment: &BTreeMap<String, String>,
    reference: &str,
    name: &str,
) -> Result<Option<SecretValue>, ConfigLoadError> {
    let hidden = environment_fallback_hidden(manager, reference, name).then(|| {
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

fn environment_fallback_hidden(manager: &RawSecretManager, reference: &str, name: &str) -> bool {
    if name.starts_with(OIDC_PREFIX) {
        return false;
    }
    let snapshot = manager
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(installed) = snapshot.as_deref() else {
        return false;
    };
    let state = read_state(installed);
    manager_read_is_consulted(state, reference)
        && matches!(
            (&installed.client, installed.system),
            (
                SecretManagerClient::Vault(_),
                Some(KeyManagementSystem::HashicorpVault)
            ) | (
                SecretManagerClient::CyberArk(_),
                Some(KeyManagementSystem::Cyberark)
            )
        )
}

fn read_state(installed: &ManagerState) -> SecretManagerReadState<'_> {
    SecretManagerReadState {
        client_exists: !matches!(installed.client, SecretManagerClient::Uninitialized),
        settings_exist: installed.settings.is_some(),
        access_mode: installed.access_mode,
        hosted_keys: installed.hosted_keys.as_deref(),
    }
}

fn warn_absent(manager: &RawSecretManager, reference: &str) {
    let snapshot = manager
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(installed) = snapshot.as_deref() else {
        return;
    };
    if manager_read_is_consulted(read_state(installed), reference) {
        tracing::warn!("{reference} is absent from the configured secret manager");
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
pub(super) fn apply_document_answers(config: &mut Config, answers: &BTreeMap<String, JsonValue>) {
    if answers.is_empty() {
        return;
    }
    let Some(model_list) = config.document.values.get_mut(MODEL_LIST) else {
        return;
    };
    let mut value = config_value_to_json(model_list);
    let mut visitor = AnswerSubstitution { answers };
    walk_entries(&mut visitor, once(&mut value), 0).unwrap_or_default();
    *model_list = json_value_to_config(value);
}

struct AnswerSubstitution<'answers> {
    answers: &'answers BTreeMap<String, JsonValue>,
}

impl ReferenceVisitor for AnswerSubstitution<'_> {
    type Error = Infallible;

    fn visit_reference(&mut self, value: &mut JsonValue) -> Result<(), Infallible> {
        let found = value
            .as_str()
            .and_then(|reference| self.answers.get(reference))
            .cloned();
        if let Some(replacement) = found {
            *value = replacement;
        }
        Ok(())
    }
}

fn config_value_to_json(value: &ConfigValue) -> JsonValue {
    match value {
        ConfigValue::Null => JsonValue::Null,
        ConfigValue::Bool(flag) => JsonValue::Bool(*flag),
        ConfigValue::Number(number) => JsonValue::Number(number.clone()),
        ConfigValue::Text(text) => JsonValue::String(text.clone()),
        ConfigValue::List(items) => {
            JsonValue::Array(items.iter().map(config_value_to_json).collect())
        }
        ConfigValue::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(key, field)| (key.clone(), config_value_to_json(field)))
                .collect(),
        ),
    }
}

fn json_value_to_config(value: JsonValue) -> ConfigValue {
    match value {
        JsonValue::Null => ConfigValue::Null,
        JsonValue::Bool(flag) => ConfigValue::Bool(flag),
        JsonValue::Number(number) => ConfigValue::Number(number),
        JsonValue::String(text) => ConfigValue::Text(text),
        JsonValue::Array(items) => {
            ConfigValue::List(items.into_iter().map(json_value_to_config).collect())
        }
        JsonValue::Object(fields) => ConfigValue::Object(
            fields
                .into_iter()
                .map(|(key, field)| (key, json_value_to_config(field)))
                .collect(),
        ),
    }
}
