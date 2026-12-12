mod tests;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sso_claims::load_claim_attributes;
use crate::types::Config;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    All,
    Admin,
    // A restricted object without a group cannot match any team.
    Group(Option<String>),
}

#[derive(Debug, Clone)]
pub struct Policy {
    pub domains: Option<Vec<String>>,
    pub role_attribute: String,
    pub access: Access,
}

impl Policy {
    pub fn load<L>(config: &Config, lookup: &L) -> Result<Self, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // The callback section keeps just the team claim projection. The original mode distinguishes strings from objects.
        let mode = config.document.general_settings.get("ui_access_mode");
        let access = match mode {
            Some(ConfigValue::Object(fields)) => group_access(fields, lookup)?,
            Some(ConfigValue::Text(value)) => {
                let name =
                    resolve_string(value.clone(), "general_settings.ui_access_mode", lookup)?;
                if name == "admin_only" {
                    Access::Admin
                } else {
                    Access::All
                }
            }
            None | Some(ConfigValue::Null) => Access::All,
            Some(ConfigValue::List(_) | ConfigValue::Number(_) | ConfigValue::Bool(_)) => {
                return Err(ConfigError::InvalidScalar {
                    path: "general_settings.ui_access_mode".to_owned(),
                    value: false,
                });
            }
        };
        let domains = lookup
            .lookup("ALLOWED_EMAIL_DOMAINS")
            .filter(|text| !text.is_empty())
            .map(|text| text.split(',').map(str::to_owned).collect());
        Ok(Self {
            access,
            domains,
            role_attribute: load_claim_attributes(lookup).role,
        })
    }
}

fn group_access(
    fields: &ConfigObject,
    lookup: &dyn EnvironmentLookup,
) -> Result<Access, ConfigError> {
    let field = |key: &str| {
        let path = format!("general_settings.ui_access_mode.{key}");
        match fields.get(key) {
            Some(ConfigValue::Text(value)) => {
                resolve_string(value.clone(), &path, lookup).map(Some)
            }
            None | Some(ConfigValue::Null) => Ok(None),
            Some(
                ConfigValue::Object(_)
                | ConfigValue::List(_)
                | ConfigValue::Number(_)
                | ConfigValue::Bool(_),
            ) => Err(ConfigError::InvalidScalar { path, value: false }),
        }
    };
    if field("type")?.as_deref() == Some("restricted_sso_group") {
        Ok(Access::Group(field("restricted_sso_group")?))
    } else {
        Ok(Access::All)
    }
}
