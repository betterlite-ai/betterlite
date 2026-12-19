mod tests;
use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::sections::Section;
use crate::sections::settings::JsonValue;
use serde::Deserialize;
const ADMIN_GROUP_PATH: &str = "litellm_settings.scim_admin_group";
const INTERNAL_PARAMS_PATH: &str = "general_settings.default_internal_user_params";
const DEFAULT_ROLE_PATH: &str = "general_settings.default_internal_user_params.user_role";
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Standalone {
    litellm_settings: Option<LitellmSettings>,
    general_settings: Option<GeneralSettings>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LitellmSettings {
    scim_upsert_user: Option<JsonValue>,
    scim_admin_group: Option<JsonValue>,
    default_internal_user_params: Option<JsonValue>,
    default_team_params: Option<JsonValue>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GeneralSettings {
    default_internal_user_params: Option<JsonValue>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScimUserRole {
    ProxyAdmin,
    ProxyAdminViewer,
    InternalUser,
    InternalUserViewer,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub scim_upsert_user: bool,
    pub scim_admin_group: Option<String>,
    pub default_user_role: Option<ScimUserRole>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            scim_upsert_user: true,
            scim_admin_group: None,
            default_user_role: None,
        }
    }
}

// The gateway keeps B1635's standalone role settings usable without a team configuration.
pub mod gateway {
    use super::{LitellmSettings, Settings as Roles, invalid_scalar, is_set, scim_admin_group};
    use crate::loader::{ConfigError, EnvironmentLookup};
    use crate::microsoft_group_sync::{GraphSettingsError, TEAM_PARAMS_PATH, load_graph_settings};
    use crate::resolve::resolve_string;
    use crate::sections::{Section, settings::JsonValue};
    use betterlite_db::budget_permission_rows::JsonData;
    use serde::Deserialize;
    use std::collections::BTreeMap;

    const ROLE: &str = "litellm_settings.default_internal_user_params.user_role";

    #[derive(Default, Deserialize)]
    pub struct Raw {
        #[serde(default)]
        litellm_settings: LitellmSettings,
    }

    #[derive(Clone, Default)]
    pub struct Settings {
        pub roles: Roles,
        pub default_team_params: BTreeMap<String, JsonData>,
    }

    impl Section for Raw {
        type Settings = Settings;
        fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
        where
            L: EnvironmentLookup,
        {
            let input = self.litellm_settings;
            let default_user_role = input
                .default_internal_user_params
                .as_ref()
                .and_then(|params| params.get("user_role"))
                .filter(|role| !role.is_null())
                .map(|role| {
                    let JsonValue::String(text) = role else {
                        return Err(invalid_scalar(ROLE, role));
                    };
                    let value = resolve_string(text.clone(), ROLE, lookup)?;
                    serde_json::from_value(JsonValue::String(value))
                        .map_err(|_error| invalid_scalar(ROLE, role))
                })
                .transpose()?;
            let roles = Roles {
                scim_upsert_user: input.scim_upsert_user.as_ref().is_none_or(is_set),
                scim_admin_group: scim_admin_group(input.scim_admin_group.as_ref())?,
                default_user_role,
            };
            let defaults = BTreeMap::from([("default_team_params", input.default_team_params)]);
            let document = BTreeMap::from([("litellm_settings", defaults)]);
            let source =
                serde_json::to_string(&document).map_err(|_error| ConfigError::InvalidScalar {
                    path: TEAM_PARAMS_PATH.to_owned(),
                    value: false,
                })?;
            let graph = load_graph_settings(&source, lookup)
                .map_err(|GraphSettingsError::Config(error)| error)?;
            Ok(Settings {
                roles,
                default_team_params: graph.default_team_params.unwrap_or_default(),
            })
        }
    }
}

impl Section for Standalone {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let litellm = self.litellm_settings.unwrap_or_default();
        let general = self.general_settings.unwrap_or_default();
        Ok(Settings {
            // bool(litellm_settings.get("scim_upsert_user", True)) keeps Python's truthiness for every present value
            scim_upsert_user: litellm.scim_upsert_user.as_ref().is_none_or(is_set),
            scim_admin_group: scim_admin_group(litellm.scim_admin_group.as_ref())?,
            default_user_role: default_user_role(general.default_internal_user_params.as_ref())?,
        })
    }
}
pub fn load_scim_role_settings<L>(source: &str, lookup: &L) -> Result<Settings, ConfigError>
where
    L: EnvironmentLookup,
{
    let (raw, _ignored) = parse_view::<Standalone>(source)?;
    Section::convert(raw, lookup)
}
// LiteLLM reads the group with litellm_settings.get("scim_admin_group") or None
fn scim_admin_group(configured: Option<&JsonValue>) -> Result<Option<String>, ConfigError> {
    let Some(value) = configured else {
        return Ok(None);
    };
    if !is_set(value) {
        return Ok(None);
    }
    match value {
        JsonValue::String(text) => Ok(Some(text.clone())),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => Err(invalid_scalar(ADMIN_GROUP_PATH, value)),
    }
}
// a configured user_role supplies the fallback, and an unknown value is outside the role literal NewUserRequest validates
fn default_user_role(configured: Option<&JsonValue>) -> Result<Option<ScimUserRole>, ConfigError> {
    let Some(value) = configured else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let JsonValue::Object(params) = value else {
        return Err(invalid_scalar(INTERNAL_PARAMS_PATH, value));
    };
    let Some(role) = params.get("user_role") else {
        return Ok(None);
    };
    if role.is_null() {
        return Ok(None);
    }
    serde_json::from_value(role.clone())
        .map(Some)
        .map_err(|_error| invalid_scalar(DEFAULT_ROLE_PATH, role))
}
fn invalid_scalar(path: &str, value: &JsonValue) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: matches!(value, JsonValue::Bool(true)),
    }
}
fn is_set(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(flag) => *flag,
        JsonValue::Number(number) => number.as_f64().is_some_and(|float| float != 0.0_f64),
        JsonValue::String(text) => !text.is_empty(),
        JsonValue::Array(items) => !items.is_empty(),
        JsonValue::Object(entries) => !entries.is_empty(),
    }
}
