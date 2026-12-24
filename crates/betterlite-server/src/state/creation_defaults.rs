mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_user_lookup::lookup::UserDefaultsSource;
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::auth_user_lookup::{DefaultUserParams, parse_user_defaults};
use betterlite_config::sections::default_user_teams::{self, Settings as DefaultTeams};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::team_limits::{DefaultTeamParams, parse_team_params};
use betterlite_config::sections::team_state::{self, AvailableTeams};
use betterlite_config::types::Config;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use crate::state::shared::Shared;

const USER_PARAMS_KEY: &str = "default_internal_user_params";
const TEAM_PARAMS_KEY: &str = "default_team_params";

// litellm.default_internal_user_params and the two views LiteLLM reads from it, replaced as one value
#[derive(Clone, Debug, Default)]
pub struct UserDefaults {
    pub params: Option<DefaultUserParams>,
    pub available_teams: AvailableTeams,
    pub teams: DefaultTeams,
}

// The config file's user and team defaults; a stored litellm_settings row replaces them from the next call on
#[derive(Default)]
pub struct CreationDefaults {
    users: UserDefaults,
    team_params: Option<DefaultTeamParams>,
    overrides: Arc<RuntimeOverrides>,
    environment: BTreeMap<String, String>,
}

impl CreationDefaults {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let sections = &config.sections;
        Self {
            users: UserDefaults {
                params: sections
                    .auth_user_lookup
                    .default_internal_user_params
                    .clone(),
                available_teams: sections.team_state.available_teams.clone(),
                teams: sections.default_user_teams.clone(),
            },
            team_params: sections.team_limits.default_team_params.clone(),
            overrides: Arc::clone(&shared.config_sync.runtime_overrides),
            environment: shared.environment.clone(),
        }
    }

    // get_user_object, new_user and the member writes read the module attribute per call
    #[must_use]
    pub fn users(&self) -> UserDefaults {
        self.overrides
            .current(USER_PARAMS_KEY, &self.users, |value| {
                stored_users(value, &self.environment)
            })
    }

    // new_team reads litellm.default_team_params per call
    #[must_use]
    pub fn team_params(&self) -> Option<DefaultTeamParams> {
        self.overrides
            .current(TEAM_PARAMS_KEY, &self.team_params, |value| {
                parse_team_params(value, &self.environment).map(Some)
            })
    }
}

impl UserDefaultsSource for CreationDefaults {
    fn defaults(&self) -> Option<DefaultUserParams> {
        self.users().params
    }
}

// one stored value feeds all three views, so a value one view refuses keeps all three at their running values
fn stored_users(
    value: &JsonValue,
    environment: &BTreeMap<String, String>,
) -> Result<UserDefaults, ConfigError> {
    let params = parse_user_defaults(value, environment)?;
    let teams = default_user_teams::teams(params.as_ref())?;
    Ok(UserDefaults {
        available_teams: team_state::available_teams(params.as_ref()),
        teams: DefaultTeams { teams },
        params,
    })
}
