use crate::config_override_support::environment::RuntimeEnvironment;
use crate::python_hooks::PythonHooks;
use crate::sso_browser_session::custom::{CustomSso, HookError};
use crate::sso_settings_routes::state::SharedRuntimeEnvironment;
use betterlite_config::microsoft_group_sync::Settings as GraphSettings;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_config::sso::boot_environment;
use betterlite_config::types::Config;
use std::sync::{Arc, Mutex};

pub struct Generation {
    pub(super) config: Arc<Config>,
    pub(super) general: SettingsStore,
    pub(super) hook: Option<Arc<CustomSso>>,
    pub(super) graph: GraphSettings,
    pub(super) environment: Arc<SharedRuntimeEnvironment>,
}

impl Generation {
    pub async fn load(
        config: Arc<Config>,
        general: SettingsStore,
        mut runtime: RuntimeEnvironment,
        graph: GraphSettings,
        hooks: &PythonHooks,
    ) -> Result<(Arc<Self>, Arc<SharedRuntimeEnvironment>), HookError> {
        let hook = CustomSso::load(hooks, &general).await?.map(Arc::new);
        runtime.boot = boot_environment(&config, runtime.boot);
        let environment = Arc::new(SharedRuntimeEnvironment(Mutex::new(runtime)));
        let generation = Self {
            config,
            general,
            hook,
            graph,
            environment: Arc::clone(&environment),
        };
        Ok((Arc::new(generation), environment))
    }
}
