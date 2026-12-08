mod tests;

use betterlite_secret_managers::secret_lookup::text_to_bool;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

pub const EXPERIMENTAL_UI_LOGIN_ENV: &str = "EXPERIMENTAL_UI_LOGIN";

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub experimental_ui_login: Option<bool>,
}

impl Settings {
    // the source attempts the UI blob unless the resolved setting is an explicit false
    #[must_use]
    pub const fn attempts_ui_login(&self) -> bool {
        !matches!(self.experimental_ui_login, Some(false))
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            // get_secret_bool reads only true and false after trimming and folding case; other text is unset
            experimental_ui_login: lookup
                .lookup(EXPERIMENTAL_UI_LOGIN_ENV)
                .as_deref()
                .and_then(text_to_bool),
        })
    }
}
