mod tests;

use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::Error as DeserializeError;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::auth_user_lookup;
use crate::sections::auth_user_lookup::DefaultUserParams;

pub const TEAMS_PATH: &str = "litellm_settings.default_internal_user_params.teams";

// reuse auth_user_lookup's view of default_internal_user_params; transparent keeps serde_ignored reporting unknown keys
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw {
    users: auth_user_lookup::Raw,
}

// litellm/proxy/_types.py NewUserRequestTeam: team_id is required, the budget defaults to None and the role to "user"
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultTeamRecord {
    pub team_id: String,
    pub max_budget_in_team: Option<Decimal>,
    pub user_role: DefaultTeamRole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultTeamRole {
    User,
    Admin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultTeam {
    Id(String),
    Record(DefaultTeamRecord),
}

// check_if_default_team_set's three outcomes: no teams, the typed list, or the value it logs and drops
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Teams {
    #[default]
    Absent,
    Configured(Vec<DefaultTeam>),
    Invalid(JsonData),
}

impl Teams {
    // check_if_default_team_set: the mixed value is logged at ERROR with the teams value and reads as None
    #[must_use]
    pub fn check(&self) -> Option<&[DefaultTeam]> {
        match self {
            Self::Absent => None,
            Self::Configured(teams) => Some(teams),
            Self::Invalid(value) => {
                tracing::error!(
                    teams = ?value,
                    "Invalid team type in default internal user params"
                );
                None
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub teams: Teams,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let users = self.users.convert(lookup)?;
        let teams = teams(users.default_internal_user_params.as_ref())?;
        Ok(Settings { teams })
    }
}

// check_if_default_team_set reads litellm.default_internal_user_params; the source iterates teams before checking it is a list
pub fn teams(params: Option<&DefaultUserParams>) -> Result<Teams, ConfigError> {
    let Some(record) = params else {
        return Ok(Teams::Absent);
    };
    let Some(value) = record.values.get("teams") else {
        return Ok(Teams::Absent);
    };
    match value {
        JsonData::Null => Ok(Teams::Absent),
        JsonData::String(text) => Ok(Teams::Configured(
            text.chars()
                .map(|character| DefaultTeam::Id(character.to_string()))
                .collect(),
        )),
        JsonData::Object(entries) => Ok(Teams::Configured(
            entries
                .keys()
                .map(|name| DefaultTeam::Id(name.clone()))
                .collect(),
        )),
        JsonData::Array(items) => array_teams(items),
        JsonData::Bool(_) => Err(noniterable()),
        JsonData::Number(_) => Err(noniterable()),
    }
}

// all() over an empty list is true, so the empty list takes the string scan before the record scan; a mixed
// list matches neither scan and is dropped without building any record
fn array_teams(items: &[JsonData]) -> Result<Teams, ConfigError> {
    let ids = items
        .iter()
        .map(|item| match item {
            JsonData::String(team_id) => Some(team_id.clone()),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => None,
        })
        .collect::<Option<Vec<String>>>();
    if let Some(ids) = ids {
        return Ok(Teams::Configured(
            ids.into_iter().map(DefaultTeam::Id).collect(),
        ));
    }
    let objects = items
        .iter()
        .map(|item| match item {
            JsonData::Object(fields) => Some(fields),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Array(_) => None,
        })
        .collect::<Option<Vec<&BTreeMap<String, JsonData>>>>();
    if let Some(objects) = objects {
        let mut teams = Vec::with_capacity(objects.len());
        for (index, fields) in objects.iter().enumerate() {
            teams.push(DefaultTeam::Record(record(fields, index)?));
        }
        return Ok(Teams::Configured(teams));
    }
    Ok(Teams::Invalid(JsonData::Array(items.to_vec())))
}

// a mixed list is dropped without building any record, so a malformed dict in it never reaches model validation
fn record(
    fields: &BTreeMap<String, JsonData>,
    index: usize,
) -> Result<DefaultTeamRecord, ConfigError> {
    let Some(value) = fields.get("team_id") else {
        return Err(yaml_error(
            &format!("{TEAMS_PATH}[{index}].team_id"),
            "team_id is required",
        ));
    };
    let JsonData::String(team_id) = value else {
        return Err(yaml_error(
            &format!("{TEAMS_PATH}[{index}].team_id"),
            "team_id must be a string",
        ));
    };
    let max_budget_in_team = match fields.get("max_budget_in_team") {
        None | Some(JsonData::Null) => None,
        Some(budget) => Some(money(budget, index)?),
    };
    let user_role = match fields.get("user_role") {
        None => DefaultTeamRole::User,
        Some(JsonData::String(role)) => match role.as_str() {
            "user" => DefaultTeamRole::User,
            "admin" => DefaultTeamRole::Admin,
            _ => return Err(role_error(index)),
        },
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        ) => return Err(role_error(index)),
    };
    Ok(DefaultTeamRecord {
        team_id: team_id.clone(),
        max_budget_in_team,
        user_role,
    })
}

fn money(value: &JsonData, index: usize) -> Result<Decimal, ConfigError> {
    let path = format!("{TEAMS_PATH}[{index}].max_budget_in_team");
    let text = match value {
        JsonData::String(text) => text.clone(),
        JsonData::Number(number) => number.to_string(),
        JsonData::Null | JsonData::Bool(_) | JsonData::Array(_) | JsonData::Object(_) => {
            return Err(yaml_error(&path, "max_budget_in_team must be a number"));
        }
    };
    let trimmed = text.trim();
    trimmed
        .parse::<Decimal>()
        .or_else(|_| Decimal::from_scientific(trimmed))
        .map_err(|_source| yaml_error(&path, "max_budget_in_team must be a number"))
}

fn role_error(index: usize) -> ConfigError {
    yaml_error(
        &format!("{TEAMS_PATH}[{index}].user_role"),
        "user_role must be \"user\" or \"admin\"",
    )
}

fn noniterable() -> ConfigError {
    yaml_error(
        TEAMS_PATH,
        "teams must be a list, a string or a mapping, not a scalar",
    )
}

fn yaml_error<M>(path: &str, message: M) -> ConfigError
where
    M: Display,
{
    ConfigError::Yaml {
        source: <serde_saphyr::Error as DeserializeError>::custom(format!("{path}: {message}")),
    }
}
