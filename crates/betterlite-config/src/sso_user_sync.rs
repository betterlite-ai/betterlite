mod tests;

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup, unknown_paths};
use crate::sections::Section;
use crate::sections::auth_user_lookup::{self, DefaultUserParams};
use crate::sections::user_fields;

// The three litellm settings an SSO insert reads plus the env-only admin identity; each lives in the section that owns it.
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(skip)]
    user_values: auth_user_lookup::Raw,
    #[serde(skip)]
    user_fields: user_fields::Raw,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub default_internal_user_params: Option<DefaultUserParams>,
    pub max_internal_user_budget: Option<Number>,
    pub internal_user_budget_duration: Option<String>,
    pub proxy_admin_id: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn parse(source: &str) -> Result<(Self, BTreeSet<String>), ConfigError> {
        let (user_values, values_ignored) = <auth_user_lookup::Raw as Section>::parse(source)?;
        let (user_fields, fields_ignored) = <user_fields::Raw as Section>::parse(source)?;
        let ignored = unknown_paths(&[values_ignored, fields_ignored])
            .into_iter()
            .collect();
        Ok((
            Self {
                user_values,
                user_fields,
            },
            ignored,
        ))
    }

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let values = self.user_values.convert(lookup)?;
        let fields = self.user_fields.convert(lookup)?;
        Ok(Settings {
            default_internal_user_params: values.default_internal_user_params,
            max_internal_user_budget: fields.max_internal_user_budget,
            internal_user_budget_duration: fields.internal_user_budget_duration,
            // os.getenv returns None only when unset; an empty PROXY_ADMIN_ID matches no user, so it stays unset here
            proxy_admin_id: lookup
                .lookup("PROXY_ADMIN_ID")
                .filter(|identity| !identity.is_empty()),
        })
    }
}
