mod tests;

use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_openai::chat::deployment::openai_chain::OPENAI_ORGANIZATION;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;

pub(crate) enum Withheld {
    Audio,
    Organization,
}

pub(crate) struct ManagedEnvironment {
    pub(crate) secrets: LiveSecrets,
    pub(crate) runtime: Handle,
    pub(crate) withheld: Option<Withheld>,
    pub(crate) asked: AtomicBool,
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
        let withheld = match self.withheld {
            // The OpenAI audio transport reads these once in its own route's order.
            Some(Withheld::Audio) => matches!(
                name,
                "OPENAI_BASE_URL" | "OPENAI_API_BASE" | "OPENAI_API_KEY" | OPENAI_ORGANIZATION
            ),
            Some(Withheld::Organization) => name == OPENAI_ORGANIZATION,
            None => false,
        };
        if withheld {
            self.asked.store(true, Ordering::Relaxed);
            return None;
        }
        self.runtime.block_on(read_default(&self.secrets, name))
    }

    // get_llm_provider's plain endpoint branches overwrite dynamic_api_key with get_secret_str, so the call's key loses
    fn endpoint_key(&self, _key: Option<&SecretString>, names: &[&str]) -> Option<SecretString> {
        self.first_secret(names)
    }
}
