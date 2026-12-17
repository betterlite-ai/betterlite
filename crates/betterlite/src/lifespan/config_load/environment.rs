use std::collections::BTreeMap;
use std::panic;
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};

use betterlite_config::types::Config;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use tokio::sync::{Mutex, oneshot};

use super::error::ConfigLoadError;
use super::values::config_map;
use crate::config_boot::environment::env_overlay;

pub async fn resolve_environment(
    config: &Config,
    process_env: &BTreeMap<String, String>,
    secrets: &SecretLookup,
) -> Result<Arc<Mutex<BTreeMap<String, String>>>, ConfigLoadError> {
    let raw = config_map(config);
    let process = process_env.clone();
    let lookup = secrets.clone();
    let (sender, receiver) = oneshot::channel();
    let worker = Builder::new()
        .name("config-load-environment".to_owned())
        .spawn(move || {
            let outcome = env_overlay(&raw, &process, &lookup);
            let _sent = sender.send(outcome);
        })
        .map_err(|source| ConfigLoadError::EnvironmentThread { source })?;
    let received = receiver.await;
    join_worker(worker);
    let overlay = received
        .map_err(|_canceled| ConfigLoadError::EnvironmentCanceled)?
        .map_err(|source| ConfigLoadError::ConfigBoot(Box::new(source)))?;
    Ok(Arc::new(Mutex::new(overlay)))
}

fn join_worker(worker: JoinHandle<()>) {
    match worker.join() {
        Ok(()) => {}
        Err(payload) => panic::resume_unwind(payload),
    }
}
