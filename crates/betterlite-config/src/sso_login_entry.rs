use betterlite_env::EnvError;

use crate::google_sso::{GoogleSsoSettings, load_google_sso_settings};
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::saml_provider::{SamlProviderSettings, load_saml_provider_settings};
use crate::sections::microsoft_sso;
use crate::sections::settings::SettingsStore;
use crate::sso_identity_bridge::{SsoIdentityBridgeSettings, load_bridge_settings};
use crate::sso_mappings::{SsoMappingSources, load_mapping_sources};
use crate::sso_pkce::{PkceSettings, load_pkce_settings};
use crate::types::Config;

#[cfg(test)]
mod tests;

const DISABLE_ADMIN_UI_ENV: &str = "DISABLE_ADMIN_UI";
const CUSTOM_SIGN_IN_HANDLER_KEY: &str = "custom_ui_sso_sign_in_handler";

// Everything the login entry branches on: the shared sections it renders and redirects with, the provider presence, and the two settings only this route reads.
#[derive(Debug, Clone, Default)]
pub struct LoginEntrySettings {
    pub disable_admin_ui: bool,
    pub custom_ui_sso_sign_in_handler: bool,
    pub providers: SsoIdentityBridgeSettings,
    pub google: GoogleSsoSettings,
    pub microsoft: microsoft_sso::Settings,
    pub mappings: SsoMappingSources,
    pub saml: SamlProviderSettings,
    pub pkce: PkceSettings,
    pub login_form: crate::sections::login_form::Settings,
    pub login_return: crate::sections::login_return::Settings,
}

pub fn load_login_entry_settings<L>(
    config: &Config,
    general_settings: &SettingsStore,
    lookup: &L,
) -> Result<LoginEntrySettings, ConfigError>
where
    L: EnvironmentLookup,
{
    Ok(LoginEntrySettings {
        disable_admin_ui: disable_admin_ui(lookup)?,
        custom_ui_sso_sign_in_handler: has_custom_sign_in_handler(general_settings),
        providers: load_bridge_settings(lookup),
        google: load_google_sso_settings(lookup),
        microsoft: config.sections.microsoft_sso.clone(),
        mappings: load_mapping_sources(lookup),
        saml: load_saml_provider_settings(lookup)?,
        pkce: load_pkce_settings(lookup),
        login_form: config.sections.login_form.clone(),
        login_return: config.sections.login_return.clone(),
    })
}

// os.getenv("DISABLE_ADMIN_UI") through the shared env parser: absent or empty leaves the UI on, and other text is a load error
fn disable_admin_ui<L>(lookup: &L) -> Result<bool, EnvError>
where
    L: EnvironmentLookup,
{
    let text = lookup.lookup(DISABLE_ADMIN_UI_ENV).unwrap_or_default();
    betterlite_env::flag(DISABLE_ADMIN_UI_ENV, &text).map(|flag| flag.unwrap_or(false))
}

// `general_settings.get(key, None) is not None` at startup: a null value leaves the open-source fallback in place
fn has_custom_sign_in_handler(general_settings: &SettingsStore) -> bool {
    general_settings
        .get(CUSTOM_SIGN_IN_HANDLER_KEY)
        .is_some_and(|value| !value.is_null())
}
