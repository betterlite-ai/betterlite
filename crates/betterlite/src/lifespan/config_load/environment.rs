use std::panic;
use std::sync::Arc;
use std::thread::Builder;

use betterlite_config::types::Config;
use betterlite_config::ui_settings::HEALTH_DETAILS_SETTING;
use betterlite_db::database_reencryption::SALT_KEY_ENV_VAR;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::{Mutex, oneshot};

use super::error::ConfigLoadError;
use super::values::json_object;
use crate::config_boot::environment::env_overlay;
use crate::db_config_overlay::environ::{ENVIRONMENT_PREFIX, Resolver};
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::ports::Env;
use crate::startup_checks::database_steps::settings::effective_master_key;

struct Exports {
    environment: Env,
    master_key: Option<SecretString>,
    public_details: Option<bool>,
    storage: bool,
}

pub async fn resolve_environment(
    config: &mut Config,
    process_env: &Env,
    secrets: &SecretLookup,
) -> Result<Arc<Mutex<Env>>, LifespanError> {
    let document = config.clone();
    let process = process_env.clone();
    let lookup = secrets.clone();
    let (sender, receiver) = oneshot::channel();
    let worker = Builder::new()
        .name("config-load-environment".to_owned())
        .spawn(move || {
            let _sent = sender.send(exports(&document, &process, &lookup));
        })
        .map_err(|source| ConfigLoadError::EnvironmentThread { source })?;
    let answer = receiver.await;
    match worker.join() {
        Ok(()) => {}
        Err(payload) => panic::resume_unwind(payload),
    }
    let loaded = answer.map_err(|_canceled| ConfigLoadError::EnvironmentCanceled)??;
    if let Some(details) = loaded.public_details {
        config.sections.health_readiness.allow_public_details = details;
    }
    config.sections.model_public_settings.store_model_in_db = loaded.storage;
    let general = &mut config.general_settings;
    general.master_key = loaded.master_key;
    general.cipher.signing_key = loaded
        .environment
        .get(SALT_KEY_ENV_VAR)
        .map(|salt| SecretString::from(salt.as_str()))
        .or_else(|| general.master_key.clone());
    Ok(Arc::new(Mutex::new(loaded.environment)))
}

// get_config resolves references against one environment before load_config exports any YAML keys.
fn exports(
    config: &Config,
    process: &Env,
    lookup: &SecretLookup,
) -> Result<Exports, LifespanError> {
    let mut raw = json_object(&config.document.values);
    let resolver = Resolver {
        lookup,
        env: process,
    };
    resolver
        .resolve_entries(raw.get_mut("environment_variables"), 0)
        .map_err(|error| StepError::new("environment_variables", error))?;
    let public_details = if let Some(ConfigValue::Text(reference)) =
        config.document.general_settings.get(HEALTH_DETAILS_SETTING)
        && reference.starts_with(ENVIRONMENT_PREFIX)
    {
        Some(flag(lookup, process, reference)?)
    } else {
        None
    };
    let environment = env_overlay(&raw, process, lookup)
        .map_err(|source| ConfigLoadError::ConfigBoot(Box::new(source)))?;
    // Only a populated general_settings block reassigns the key after the file exports.
    let key_env = if config.document.general_settings.is_empty() {
        process
    } else {
        &environment
    };
    let master_key = effective_master_key(config, key_env, lookup)
        .map_err(|source| ConfigLoadError::SecretLookup(Box::new(source)))?;
    Ok(Exports {
        storage: flag(lookup, &environment, "STORE_MODEL_IN_DB")?,
        environment,
        master_key,
        public_details,
    })
}

fn flag(lookup: &SecretLookup, env: &Env, key: &str) -> Result<bool, LifespanError> {
    let value = lookup
        .get_secret(env, key, None)
        .map_err(|source| ConfigLoadError::SecretLookup(Box::new(source)))?;
    match value {
        Some(SecretValue::Bool(enabled)) => Ok(enabled),
        Some(SecretValue::Text(text)) => {
            let name = key.strip_prefix(ENVIRONMENT_PREFIX).unwrap_or(key);
            Ok(betterlite_env::flag(name, text.expose_secret())?.unwrap_or(false))
        }
        None => Ok(false),
    }
}
