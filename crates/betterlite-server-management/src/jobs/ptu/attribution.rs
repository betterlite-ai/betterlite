use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_config::sections::deployment_construction::off_runtime;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;

// is_ptu_cost_attribution_enabled, behind a port so a test answers without the process environment.
#[async_trait]
pub trait PtuAttribution: Send + Sync {
    async fn enabled(&self) -> bool;
}

// The flag reads os.environ on every call, with the config's environment_variables section laid over it as startup exports that section into os.environ.
pub struct EnvironmentAttribution {
    pub configured: BTreeMap<String, Option<SecretString>>,
    pub secrets: Arc<SecretLookup>,
}

#[async_trait]
impl PtuAttribution for EnvironmentAttribution {
    async fn enabled(&self) -> bool {
        let mut environment = process_environment();
        for (name, value) in &self.configured {
            let text = value
                .as_ref()
                .map_or_else(String::new, |secret| secret.expose_secret().to_owned());
            environment.insert(name.clone(), text);
        }
        let secrets = Arc::clone(&self.secrets);
        let mut readers = JoinSet::new();
        readers.spawn_blocking(move || off_runtime(|| load_ptu_cost_flag(&secrets, &environment)));
        matches!(readers.join_next().await, Some(Ok(Ok(true))))
    }
}
