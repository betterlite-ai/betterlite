mod tests;

use crate::loader::{ConfigError, EnvironmentLookup, parse_view, unknown_paths};
use crate::resolve::resolve_string;
use crate::sections::{Section, session_token_codec};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(skip)]
    budget: session_token_codec::Raw,
    #[serde(default)]
    general_settings: General,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
struct General {
    litellm_key_header_name: Option<String>,
}

impl Default for General {
    fn default() -> Self {
        Self {
            litellm_key_header_name: Some("Authorization".to_owned()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub username: String,
    pub password: Option<SecretString>,
    pub admin_id: String,
    pub experimental: Option<bool>,
    pub database_configured: bool,
    pub budget: Option<Decimal>,
    pub auth_header: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            username: "admin".to_owned(),
            password: None,
            admin_id: LITELLM_PROXY_ADMIN_NAME.to_owned(),
            experimental: None,
            database_configured: false,
            budget: Some(Decimal::ONE),
            auth_header: General::default().litellm_key_header_name,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn parse(source: &str) -> Result<(Self, BTreeSet<String>), ConfigError> {
        let (mut raw, header_ignored) = parse_view::<Self>(source)?;
        let (budget, budget_ignored) = session_token_codec::Raw::parse(source)?;
        raw.budget = budget;
        let ignored = unknown_paths(&[header_ignored, budget_ignored])
            .into_iter()
            .collect();
        Ok((raw, ignored))
    }

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let auth_header = self
            .general_settings
            .litellm_key_header_name
            .map(|text| resolve_string(text, "general_settings.litellm_key_header_name", lookup))
            .transpose()?;
        Ok(Settings {
            username: lookup
                .lookup("UI_USERNAME")
                .unwrap_or_else(|| "admin".to_owned()),
            password: lookup.lookup("UI_PASSWORD").map(SecretString::from),
            admin_id: lookup
                .lookup("PROXY_ADMIN_ID")
                .unwrap_or_else(|| LITELLM_PROXY_ADMIN_NAME.to_owned()),
            experimental: lookup
                .lookup("EXPERIMENTAL_UI_LOGIN")
                .as_deref()
                .and_then(text_to_bool),
            database_configured: lookup.lookup("DATABASE_URL").is_some(),
            budget: self.budget.convert(lookup)?.max_ui_session_budget,
            auth_header,
        })
    }
}
