mod tests;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::settings::SettingsStore;
use crate::sections::{Section as _, auth_context_sources, login_form, microsoft_sso};
use crate::sso_browser_session::Policy;
use crate::sso_login_entry::{LoginEntrySettings, load_login_entry_settings};
use crate::sso_status_debug;
use crate::sso_user_sync;
use crate::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::sync::Arc;

pub struct Snapshot {
    pub config: Arc<Config>,
    pub login: LoginEntrySettings,
    pub policy: Policy,
    pub sync: sso_user_sync::Settings,
}

// Seed RuntimeEnvironment before management publishes any overrides, including removals.
#[must_use]
pub fn boot_environment(
    config: &Config,
    mut boot: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    for (name, value) in &config.environment_variables {
        if let Some(text) = value {
            boot.insert(name.clone(), text.expose_secret().to_owned());
        }
    }
    boot
}

impl Snapshot {
    pub fn load<L>(loaded: &Config, general: &SettingsStore, env: &L) -> Result<Self, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut config = loaded.clone();
        let sections = &mut config.sections;
        sections.microsoft_sso = microsoft_sso::Settings::resolve_environment(env);
        sections.auth_context_sources = auth_context_sources::Raw::default().convert(env)?;
        let mut status = sso_status_debug::Raw::default().convert(env)?;
        status.default_team_disabled |= matches!(
            loaded
                .document
                .general_settings
                .get("default_team_disabled"),
            Some(ConfigValue::Bool(true))
        );
        sections.trusted_network.proxy_base_url = status.proxy_base_url.clone().unwrap_or_default();
        sections.sso_status_debug = status;
        let mut form = login_form::Raw::default().convert(env)?;
        form.hide_default_credentials_hint = sections.login_form.hide_default_credentials_hint;
        sections.login_form = form;
        let sync = sso_user_sync::Settings {
            default_internal_user_params: sections
                .auth_user_lookup
                .default_internal_user_params
                .clone(),
            max_internal_user_budget: sections.user_fields.max_internal_user_budget.clone(),
            internal_user_budget_duration: sections
                .user_fields
                .internal_user_budget_duration
                .clone(),
            proxy_admin_id: env.lookup("PROXY_ADMIN_ID").filter(|id| !id.is_empty()),
        };
        Ok(Self {
            login: load_login_entry_settings(&config, general, env)?,
            policy: Policy::load(&config, env)?,
            sync,
            config: Arc::new(config),
        })
    }
}
