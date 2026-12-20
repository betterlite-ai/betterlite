use super::{LitellmSettings, ScimUserRole, Settings as Roles, invalid_scalar};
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

fn resolve_role(
    role: &JsonValue,
    lookup: &dyn EnvironmentLookup,
) -> Result<ScimUserRole, ConfigError> {
    let JsonValue::String(text) = role else {
        return Err(invalid_scalar(ROLE, role));
    };
    let value = resolve_string(text.clone(), ROLE, lookup)?;
    serde_json::from_value(JsonValue::String(value)).map_err(|_error| invalid_scalar(ROLE, role))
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
            .map(|role| resolve_role(role, lookup))
            .transpose()?;
        let roles = input.roles(default_user_role)?;
        let Some(params) = input.default_team_params else {
            return Ok(Settings {
                roles,
                default_team_params: BTreeMap::new(),
            });
        };
        let defaults = BTreeMap::from([("default_team_params", params)]);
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
