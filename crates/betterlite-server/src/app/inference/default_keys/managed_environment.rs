mod tests;

use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;

// get_secret per name over the live manager and map; the withheld names are ones the call's LiteLLM branch never reads
pub(super) struct ManagedEnvironment {
    pub(super) secrets: LiveSecrets,
    pub(super) runtime: Handle,
    pub(super) withheld: &'static [&'static str],
    pub(super) asked: AtomicBool,
}

// a failed read counts as unset, and the warning names the variable only
pub(super) async fn read_default(secrets: &LiveSecrets, name: &str) -> Option<SecretString> {
    match secrets.secret_str(name).await {
        Ok(value) => value,
        Err(_error) => {
            tracing::warn!(name, "could not read provider default");
            None
        }
    }
}

impl EnvironmentLookup for ManagedEnvironment {
    fn lookup(&self, name: &str) -> Option<String> {
        self.secret(name)
            .map(|value| value.expose_secret().to_owned())
    }

    // Handle::block_on panics on a runtime worker, so the resolution runs on the blocking pool
    fn secret(&self, name: &str) -> Option<SecretString> {
        if self.withheld.contains(&name) {
            self.asked.store(true, Ordering::Relaxed);
            return None;
        }
        self.runtime.block_on(read_default(&self.secrets, name))
    }
}
