use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::mcp_env_values::MCP_STDIO_ENABLED_ENV_VAR;

mod tests;

const AUTO_REDIRECT_NAME: &str = "AUTO_REDIRECT_UI_LOGIN_TO_SSO";
const DISABLE_ADMIN_UI_NAME: &str = "DISABLE_ADMIN_UI";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(default)]
    auto_redirect_ui_login_to_sso: Option<LiteralBoolean>,
}

// LiteLLM tests this key with `is True`, so a string "true" and every other value leave it off
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LiteralBoolean {
    Boolean(bool),
    Other(IgnoredAny),
}

// The task declares a bool; the newtype keeps clippy's struct_excessive_bools off the three-field settings
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiDiscoveryFlag(pub bool);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub auto_redirect_ui_login_to_sso: UiDiscoveryFlag,
    pub admin_ui_disabled: UiDiscoveryFlag,
    pub mcp_stdio_enabled: UiDiscoveryFlag,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let auto_redirect_text = lookup.lookup(AUTO_REDIRECT_NAME).unwrap_or_default();
        let admin_ui_text = lookup.lookup(DISABLE_ADMIN_UI_NAME).unwrap_or_default();
        let mcp_stdio_text = lookup.lookup(MCP_STDIO_ENABLED_ENV_VAR).unwrap_or_default();
        Ok(Settings {
            auto_redirect_ui_login_to_sso: UiDiscoveryFlag(
                betterlite_env::flag(AUTO_REDIRECT_NAME, &auto_redirect_text)?.unwrap_or(false)
                    || matches!(
                        self.general_settings.auto_redirect_ui_login_to_sso,
                        Some(LiteralBoolean::Boolean(true))
                    ),
            ),
            admin_ui_disabled: UiDiscoveryFlag(
                betterlite_env::flag(DISABLE_ADMIN_UI_NAME, &admin_ui_text)?.unwrap_or(false),
            ),
            mcp_stdio_enabled: UiDiscoveryFlag(
                betterlite_env::flag(MCP_STDIO_ENABLED_ENV_VAR, &mcp_stdio_text)?.unwrap_or(false),
            ),
        })
    }
}
