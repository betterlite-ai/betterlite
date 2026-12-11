use super::{
    error::RouteError,
    state::{CyberArkControl, Runtime},
};
use crate::db_settings_reload::ports::SecretManagerSelection as _;
use crate::settings_api::override_environment::snapshot_mapping;
use betterlite_openai::openai_base_config::Object;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::config_override_support::{
    environment::{EnvironmentSnapshot, project_environment},
    models::OverrideKind,
    state::{
        SecretManagerControl, SecretManagerInitError, clear_cyberark_state,
        restore_cyberark_runtime, snapshot_cyberark_boot_env,
    },
};

struct RestoreControl<'runtime> {
    control: &'runtime mut dyn CyberArkControl,
    snapshot: EnvironmentSnapshot,
}
impl SecretManagerControl for RestoreControl<'_> {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        self.control.active_manager()
    }
    fn drop_active_manager(&mut self) {
        self.control.drop_active_manager();
    }
    fn initialize(&mut self, kind: KeyManagementSystem) -> Result<(), SecretManagerInitError> {
        // B1646 logs this error; dependency diagnostics must never carry credentials into that log.
        self.control
            .initialize(kind, &self.snapshot)
            .map_err(|_| SecretManagerInitError {
                message: "CyberArk runtime restoration failed".to_owned(),
            })
    }
}
impl Runtime {
    pub(super) fn apply(&mut self, values: &Object) -> Result<Object, RouteError> {
        let snapshot = self.environment.snapshot();
        snapshot_cyberark_boot_env(&mut self.marker, &snapshot);
        let previous = snapshot_mapping(OverrideKind::CyberArk, &snapshot);
        self.environment
            .apply(&project_environment(OverrideKind::CyberArk, values));
        if let Err(source) = self
            .control
            .initialize(KeyManagementSystem::Cyberark, &self.environment.snapshot())
        {
            self.environment
                .apply(&project_environment(OverrideKind::CyberArk, &previous));
            return Err(RouteError::Initialize(source));
        }
        Ok(previous)
    }
    pub(super) fn restore(&mut self, previous: Option<&Object>) {
        let boot = self.marker.cyberark_boot_env.clone().unwrap_or_default();
        let target = previous.unwrap_or(&boot);
        self.environment
            .apply(&project_environment(OverrideKind::CyberArk, target));
        let mut bridge = RestoreControl {
            control: self.control.as_mut(),
            snapshot: self.environment.snapshot(),
        };
        match previous {
            Some(values) => restore_cyberark_runtime(
                &mut self.environment,
                &mut self.marker,
                &mut bridge,
                values,
            ),
            None => clear_cyberark_state(&mut self.environment, &mut self.marker, &mut bridge),
        }
    }
}
