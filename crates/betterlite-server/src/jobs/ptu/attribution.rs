use std::collections::BTreeMap;

use betterlite_config::loader::startup::process_environment;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::{ExposeSecret as _, SecretString};

// is_ptu_cost_attribution_enabled, behind a port so a test answers without the process environment.
pub trait PtuAttribution: Send + Sync {
    fn enabled(&self) -> bool;
}

// The flag reads os.environ on every call, with the config's environment_variables section laid over it as startup exports that section into os.environ.
pub struct EnvironmentAttribution {
    pub configured: BTreeMap<String, Option<SecretString>>,
}

impl PtuAttribution for EnvironmentAttribution {
    fn enabled(&self) -> bool {
        let mut environment = process_environment();
        for (name, value) in &self.configured {
            let text = value
                .as_ref()
                .map_or_else(String::new, |secret| secret.expose_secret().to_owned());
            environment.insert(name.clone(), text);
        }
        let lookup = SecretLookup::environment_only();
        load_ptu_cost_flag(&lookup, &environment)
    }
}
