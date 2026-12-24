use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use serde::Deserialize;

mod tests;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Raw {
    general_settings: General,
}

#[derive(Debug, Default, Deserialize)]
struct General {
    default_team_disabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub debug_enabled: bool,
    pub proxy_base_url: Option<String>,
    pub logout_url: Option<String>,
    pub api_doc_base_url: Option<String>,
    pub default_team_disabled: bool,
    pub max_spendlog_rows: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            debug_enabled: false,
            proxy_base_url: None,
            logout_url: None,
            api_doc_base_url: None,
            default_team_disabled: false,
            max_spendlog_rows: 1_000_000,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            debug_enabled: betterlite_env::flag(
                "ENABLE_SSO_DEBUG",
                &lookup.lookup("ENABLE_SSO_DEBUG").unwrap_or_default(),
            )?
            .unwrap_or(false),
            proxy_base_url: lookup.lookup("PROXY_BASE_URL"),
            logout_url: lookup.lookup("PROXY_LOGOUT_URL"),
            api_doc_base_url: lookup.lookup("LITELLM_UI_API_DOC_BASE_URL"),
            default_team_disabled: self.general_settings.default_team_disabled.unwrap_or(false)
                || betterlite_env::flag(
                    "PROXY_DEFAULT_TEAM_DISABLED",
                    &lookup
                        .lookup("PROXY_DEFAULT_TEAM_DISABLED")
                        .unwrap_or_default(),
                )?
                .unwrap_or(false),
            max_spendlog_rows: betterlite_env::number(
                "MAX_SPENDLOG_ROWS_TO_QUERY",
                &lookup
                    .lookup("MAX_SPENDLOG_ROWS_TO_QUERY")
                    .unwrap_or_default(),
            )?
            .unwrap_or(1_000_000),
        })
    }
}
